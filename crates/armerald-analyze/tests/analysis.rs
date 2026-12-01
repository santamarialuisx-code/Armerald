//! End-to-end tests for the analysis pass, over hand-built synthetic cartridges.
//!
//! Every fixture is a 32 KiB image with a valid header and hand-encoded instructions, so
//! the tests exercise exactly the paths being asserted and never touch the real cartridge.

use armerald_analyze::report::{Classification, DiscoverySource, UnresolvedKind};
use armerald_analyze::{AnalysisOptions, SymbolOverlay, Terminator, analyze};
use armerald_arm::Mode;
use armerald_core::{ROM_BASE, Rom};

/// Smallest image the loader accepts, which keeps the fixtures cheap.
const IMAGE_SIZE: usize = 0x8000;
/// First address inside the fixture that is not header.
const CODE_BASE: u32 = ROM_BASE + 0x0200;

/// Builds an ARM branch instruction from `from` to `to`.
fn branch(from: u32, to: u32, link: bool) -> u32 {
    let delta = (i64::from(to) - (i64::from(from) + 8)) >> 2;
    (u32::from(link) << 24) | 0xEA00_0000 | (delta as u32 & 0x00FF_FFFF)
}

/// A synthetic cartridge under construction.
struct Fixture {
    bytes: Vec<u8>,
}

impl Fixture {
    /// A 32 KiB image whose reset vector branches to `entry`.
    fn new(entry: u32) -> Self {
        let mut bytes = vec![0u8; IMAGE_SIZE];
        bytes[..4].copy_from_slice(&branch(ROM_BASE, entry, false).to_le_bytes());
        for (index, byte) in bytes[0x04..0xA0].iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(11).wrapping_add(5);
        }
        bytes[0xA0..0xAC].copy_from_slice(b"POKEMON EMER");
        bytes[0xAC..0xB0].copy_from_slice(b"BPES");
        bytes[0xB0..0xB2].copy_from_slice(b"01");
        bytes[0xB2] = 0x96;

        let mut checksum: u8 = 0;
        for &byte in &bytes[0xA0..=0xBC] {
            checksum = checksum.wrapping_sub(byte);
        }
        bytes[0xBD] = checksum.wrapping_sub(0x19);

        Self { bytes }
    }

    /// Writes ARM words at an absolute address.
    fn arm(mut self, address: u32, words: &[u32]) -> Self {
        let offset = (address - ROM_BASE) as usize;
        for (index, word) in words.iter().enumerate() {
            let at = offset + index * 4;
            self.bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        self
    }

    /// Writes Thumb halfwords at an absolute address.
    fn thumb(mut self, address: u32, halfwords: &[u16]) -> Self {
        let offset = (address - ROM_BASE) as usize;
        for (index, halfword) in halfwords.iter().enumerate() {
            let at = offset + index * 2;
            self.bytes[at..at + 2].copy_from_slice(&halfword.to_le_bytes());
        }
        self
    }

    fn rom(&self) -> Rom {
        Rom::from_bytes(self.bytes.clone()).expect("fixture must be a valid cartridge")
    }
}

/// Runs the analysis with the production defaults.
fn run(rom: &Rom) -> armerald_analyze::Analysis {
    analyze(rom, &AnalysisOptions::default())
}

#[test]
fn discovers_the_entry_function_and_accounts_for_every_byte() {
    let rom = Fixture::new(CODE_BASE)
        .arm(CODE_BASE, &[0xE3A0_0001, 0xE12F_FF1E]) // mov r0, #1; bx lr
        .rom();

    let analysis = run(&rom);

    // The header branch and the entry point are two functions.
    assert_eq!(analysis.functions().len(), 2);
    let entry = analysis
        .function_at(CODE_BASE)
        .expect("entry point must be discovered");
    assert_eq!(entry.mode, Mode::Arm);
    assert_eq!(entry.source, DiscoverySource::EntryPoint);
    assert_eq!(entry.instruction_count, 2);
    assert_eq!(entry.size(), 8);
    assert_eq!(entry.blocks.len(), 1);

    let coverage = analysis.coverage();
    assert_eq!(coverage.code, 12, "header branch (4) + entry function (8)");
    assert_eq!(coverage.data, 0xBC, "header payload is known data");
    assert_eq!(coverage.suspect, 0);
    assert_eq!(
        coverage.classified() + coverage.suspect + coverage.unknown,
        rom.len(),
        "every byte is in exactly one bucket"
    );
    assert!(
        analysis.unresolved().is_empty(),
        "{:?}",
        analysis.unresolved()
    );
    assert!(analysis.warnings().is_empty());
}

#[test]
fn follows_both_sides_of_a_conditional_branch() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE350_0000, // cmp r0, #0
                0x1A00_0001, // bne +1 -> 0x08000210
                0xE3A0_0000, // mov r0, #0
                0xE12F_FF1E, // bx lr
                0xE3A0_0001, // mov r0, #1
                0xE12F_FF1E, // bx lr
            ],
        )
        .rom();

    let analysis = run(&rom);
    let entry = analysis.function_at(CODE_BASE).expect("entry");
    assert_eq!(entry.blocks.len(), 3, "entry block plus both arms");

    let entry_block = analysis
        .blocks()
        .iter()
        .find(|block| block.address == CODE_BASE)
        .expect("entry block");
    assert_eq!(
        entry_block.terminator,
        Terminator::ConditionalBranch {
            target: CODE_BASE + 0x10,
            fallthrough: CODE_BASE + 0x08,
        }
    );
    assert!(analysis.function_at(CODE_BASE + 0x8).is_none());
    assert!(analysis.function_at(CODE_BASE + 0x10).is_none());
}

#[test]
fn a_literal_pool_is_data_not_instructions() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE59F_0008, // ldr r0, [pc, #8] -> 0x08000210
                0xE12F_FF1E, // bx lr
                0xE1A0_0000, // padding before the pool
                0xE1A0_0000,
                0x1234_5678, // pool word
            ],
        )
        .rom();

    let analysis = run(&rom);
    assert_eq!(
        analysis.classification_of(CODE_BASE + 0x10),
        Some(Classification::Data)
    );
    let entry = analysis.function_at(CODE_BASE).expect("entry");
    assert_eq!(entry.instruction_count, 2, "the pool is not disassembled");
    assert_eq!(entry.size(), 8);
    assert_eq!(analysis.coverage().data, 0xBC + 4);
}

#[test]
fn resolves_a_bx_through_a_literal_and_switches_to_thumb() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE59F_1008, // ldr r1, [pc, #8] -> 0x08000210
                0xE12F_FF11, // bx r1
                0xE1A0_0000,
                0xE1A0_0000,
                0x0800_0221, // odd Thumb pointer to 0x08000220
            ],
        )
        .thumb(
            0x0800_0220,
            &[0xB510, 0x2001, 0xBD10], // push {r4, lr}; movs r0, #1; pop {r4, pc}
        )
        .rom();

    let analysis = run(&rom);
    let thumb = analysis
        .function_at(0x0800_0220)
        .expect("the bx target must become a function");
    assert_eq!(thumb.mode, Mode::Thumb);
    assert_eq!(thumb.source, DiscoverySource::IndirectJump);
    assert_eq!(thumb.instruction_count, 3);
    match analysis
        .blocks()
        .iter()
        .find(|block| block.address == CODE_BASE)
        .map(|block| &block.terminator)
    {
        Some(Terminator::TailCall { target }) => assert_eq!(*target, 0x0800_0220),
        other => panic!("expected a resolved tail call, got {other:?}"),
    }
}

#[test]
fn reports_an_indirect_jump_with_no_static_target() {
    let rom = Fixture::new(CODE_BASE)
        .arm(CODE_BASE, &[0xE12F_FF10]) // bx r0
        .rom();

    let analysis = run(&rom);
    let unresolved = analysis
        .unresolved()
        .iter()
        .find(|unresolved| unresolved.kind == UnresolvedKind::IndirectBranch)
        .expect("the unknown destination must be reported");
    assert_eq!(unresolved.address, CODE_BASE);
    assert!(unresolved.detail.contains("bx r0"), "{}", unresolved.detail);
    assert_eq!(
        analysis
            .blocks()
            .iter()
            .find(|block| block.address == CODE_BASE)
            .expect("entry block")
            .terminator,
        Terminator::Indirect {
            register: armerald_arm::Reg::R0
        }
    );
}

#[test]
fn resolves_an_arm_branch_jump_table() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE08F_F100, // add pc, pc, r0, lsl #2 -> table at +8
                0xE1A0_0000, // slot skipped by the dispatch
                0xEA00_0001, // b 0x08000214
                0xEA00_0002, // b 0x0800021C
            ],
        )
        .arm(0x0800_0214, &[0xE12F_FF1E]) // bx lr
        .arm(0x0800_021C, &[0xE12F_FF1E]) // bx lr
        .rom();

    let analysis = run(&rom);
    let entry = analysis.function_at(CODE_BASE).expect("entry");
    assert_eq!(entry.blocks.len(), 3, "dispatch plus both cases");
    let entry_block = analysis
        .blocks()
        .iter()
        .find(|block| block.address == CODE_BASE)
        .expect("entry block");
    assert_eq!(entry_block.terminator, Terminator::JumpTable { entries: 2 });
    assert_eq!(
        entry_block
            .successors
            .iter()
            .filter(|successor| successor.kind == armerald_analyze::EdgeKind::JumpTable)
            .count(),
        2
    );
    assert_eq!(
        analysis.classification_of(CODE_BASE + 0x08),
        Some(Classification::Data),
        "the table words are data even though they encode branches"
    );
    assert!(
        analysis.function_at(0x0800_0214).is_none(),
        "case code is inline"
    );
}

#[test]
fn resolves_a_thumb_mov_pc_table_with_even_case_addresses() {
    // The split idiom the boot path uses: a literal table base, `lsl`/`add`/`ldr` to pick
    // the entry, then `mov pc, r0`. Thumb `mov pc` does not interwork, so the table stores
    // even Thumb addresses, and the case blocks end in a forward branch to a shared tail.
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE28F_0001, // add r0, pc, #1 -> 0x08000209
                0xE12F_FF10, // bx r0
            ],
        )
        .thumb(
            0x0800_0208,
            &[
                0x4904, // ldr r1, [pc, #0x10] -> literal at 0x0800021C
                0x0080, // lsls r0, r0, #2
                0x1840, // adds r0, r0, r1
                0x6800, // ldr r0, [r0]
                0x4687, // mov pc, r0
                0x46C0, // padding
            ],
        )
        .arm(0x0800_021C, &[0x0800_0224]) // literal: table base
        .arm(0x0800_0224, &[0x0800_0230, 0x0800_0236, 0x0800_023C]) // even Thumb targets
        .thumb(
            0x0800_0230,
            &[
                0x18D0, 0x7800, 0xE008, // case 0: adds / ldrb / b 0x08000248
                0x18D0, 0x7800, 0xE005, // case 1 at 0x08000236: halfword aligned
                0x18D0, 0x7800, 0xE002, // case 2
                0x46C0, 0x46C0, 0x46C0, // padding
                0xBC30, 0xBC02, 0x4708, // shared tail: pop, pop, bx r1
            ],
        )
        .rom();

    let analysis = run(&rom);
    for target in [0x0800_0230, 0x0800_0236, 0x0800_023C] {
        let function = analysis
            .function_at(target)
            .unwrap_or_else(|| panic!("case at {target:#010X} was not discovered"));
        assert_eq!(function.mode, Mode::Thumb);
        assert_eq!(function.source, DiscoverySource::PointerTable);
    }
    assert_eq!(
        analysis.classification_of(0x0800_0224),
        Some(Classification::Data),
        "the pointer table is data"
    );
    assert_eq!(
        analysis.function_at(0x0800_0208).expect("dispatcher").mode,
        Mode::Thumb
    );
    assert!(
        analysis
            .unresolved()
            .iter()
            .any(|unresolved| unresolved.address == 0x0800_0210),
        "the computed `mov pc` site itself stays dynamic"
    );
}

#[test]
fn an_undefined_encoding_ends_the_block_and_is_reported() {
    let rom = Fixture::new(CODE_BASE)
        .arm(CODE_BASE, &[0xE1A0_0000, 0xFFFF_FFFF])
        .rom();

    let analysis = run(&rom);
    let entry = analysis.function_at(CODE_BASE).expect("entry");
    assert_eq!(entry.instruction_count, 1);
    assert_eq!(
        analysis.classification_of(CODE_BASE + 4),
        Some(Classification::Suspect)
    );
    assert!(
        analysis
            .unresolved()
            .iter()
            .any(|unresolved| unresolved.kind == UnresolvedKind::UndefinedEncoding)
    );
}

#[test]
fn detects_an_irq_handler_installed_at_0x03007ffc() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE59F_1010, // ldr r1, [pc, #0x10] -> 0x08000218 = 0x03007FFC
                0xE28F_0010, // add r0, pc, #0x10 -> 0x0800021C
                0xE581_0000, // str r0, [r1]
                0xE12F_FF1E, // bx lr
                0xE1A0_0000,
                0xE1A0_0000,
                0x0300_7FFC, // the IRQ handler slot
            ],
        )
        .arm(0x0800_021C, &[0xE12F_FF1E])
        .rom();

    let analysis = run(&rom);
    let handler = analysis
        .function_at(0x0800_021C)
        .expect("the stored handler must be discovered");
    assert_eq!(handler.source, DiscoverySource::InterruptHandler);
    assert_eq!(handler.mode, Mode::Arm);
}

#[test]
fn detects_a_constants_only_cpuset_copy_into_iwram() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE59F_0018, // ldr r0, [pc, #0x18] -> 0x08000220 = source
                0xE59F_1018, // ldr r1, [pc, #0x18] -> 0x08000224 = IWRAM
                0xE59F_2018, // ldr r2, [pc, #0x18] -> 0x08000228 = 4 words
                0xEF00_000C, // swi CpuFastSet
                0xE12F_FF1E, // bx lr
                0xE1A0_0000,
                0xE1A0_0000,
                0xE1A0_0000,
                0x0800_0300, // source address
                0x0300_0000, // destination address
                0x0000_0004, // four words
            ],
        )
        .arm(0x0800_0300, &[0xE12F_FF1E])
        .rom();

    let analysis = run(&rom);
    let copy = analysis
        .copies()
        .iter()
        .find(|copy| copy.source == 0x0800_0300)
        .expect("the constant copy must be detected");
    assert_eq!(copy.destination, 0x0300_0000);
    assert_eq!(copy.length, 16);
    assert_eq!(
        analysis.classification_of(0x0800_0300),
        Some(Classification::CopiedCode)
    );
    assert_eq!(analysis.coverage().copied_code, 16);
}

#[test]
fn the_overlay_renames_functions_and_warns_about_undiscovered_ones() {
    let rom = Fixture::new(CODE_BASE).arm(CODE_BASE, &[0xE12F_FF1E]).rom();
    let mut analysis = run(&rom);

    let overlay = SymbolOverlay::parse(
        r#"
[meta]
version = 1
game_code = "BPES"
[functions]
"0x08000200" = "reset_entry"
"0x0800FF00" = "never_discovered"
[comments]
"0x08000200" = "Hand-written test function."
[data]
"0x08000010" = "logo_region"
"#,
    )
    .expect("overlay parses");

    analysis.apply_overlay(&overlay).expect("overlay applies");

    let entry = analysis.function_at(CODE_BASE).expect("entry");
    assert_eq!(entry.symbol(), "reset_entry");
    assert_eq!(
        analysis
            .comments()
            .get(&CODE_BASE)
            .and_then(|comments| comments.first())
            .map(String::as_str),
        Some("Hand-written test function.")
    );
    assert!(
        analysis
            .overlay_warnings()
            .iter()
            .any(|warning| warning.contains("did not discover"))
    );
    assert_eq!(analysis.data_symbols().len(), 1);

    let report = analysis.report("fixture.gba", Some("symbols.toml"));
    assert!(
        report
            .functions
            .iter()
            .any(|function| function.name == "reset_entry")
    );
    let overlay_report = report.overlay.expect("overlay section");
    assert_eq!(overlay_report.functions, 1);
    assert_eq!(overlay_report.data, 1);
}

#[test]
fn a_name_collision_is_a_hard_error() {
    let rom = Fixture::new(CODE_BASE).arm(CODE_BASE, &[0xE12F_FF1E]).rom();
    let mut analysis = run(&rom);
    let overlay = SymbolOverlay::parse("[functions]\n\"0x08000200\" = \"sub_08000000\"\n")
        .expect("overlay parses");
    // `sub_08000000` is the generated name of the header-branch function.
    assert!(matches!(
        analysis.apply_overlay(&overlay),
        Err(armerald_analyze::SymbolError::NameCollision { .. })
    ));
}

#[test]
fn the_report_is_deterministic_and_matches_the_documented_schema() {
    let rom = Fixture::new(CODE_BASE)
        .arm(CODE_BASE, &[0xE1A0_0000, 0xE12F_FF1E])
        .rom();

    let first = analyze(&rom, &AnalysisOptions::default());
    let second = analyze(&rom, &AnalysisOptions::default());
    let first_json = first.to_json_pretty("fixture.gba", None).expect("json");
    let second_json = second.to_json_pretty("fixture.gba", None).expect("json");
    assert_eq!(first_json, second_json, "same input, same on-disk bytes");

    let value: serde_json::Value = serde_json::from_str(&first_json).expect("valid JSON");
    assert_eq!(value["format"], 1);
    assert_eq!(value["rom"]["game_code"], "BPES");
    assert_eq!(value["rom"]["sha1"].as_str().map(str::len), Some(40));
    assert_eq!(value["rom"]["entry_point"], u64::from(CODE_BASE));
    assert!(value["functions"].as_array().is_some_and(|f| !f.is_empty()));
    assert!(value["coverage"]["banks"].as_array().is_some());

    let coverage = &value["coverage"];
    let total = coverage["total_bytes"].as_u64().expect("total");
    let parts = [
        "code_bytes",
        "data_bytes",
        "suspect_bytes",
        "copied_code_bytes",
        "unknown_bytes",
    ]
    .iter()
    .map(|key| coverage[*key].as_u64().expect("bucket"))
    .sum::<u64>();
    assert_eq!(parts, total);
}

#[test]
fn the_markdown_report_covers_the_same_numbers() {
    let rom = Fixture::new(CODE_BASE).arm(CODE_BASE, &[0xE12F_FF1E]).rom();
    let analysis = run(&rom);
    let markdown = armerald_analyze::report::coverage_markdown(&analysis, "fixture.gba", None);
    assert!(markdown.contains("# Static analysis coverage"));
    assert!(markdown.contains("| Code |"));
    assert!(markdown.contains("## Unresolved destinations"));
    assert!(markdown.contains("## Method and limits"));
    assert!(markdown.contains("fixture.gba"));
    assert!(markdown.contains("0x08000200"));
}

#[test]
fn max_blocks_per_root_bounds_the_walk() {
    let rom = Fixture::new(CODE_BASE)
        .arm(
            CODE_BASE,
            &[
                0xE350_0000, // cmp r0, #0
                0x1A00_0001, // bne
                0xE3A0_0000,
                0xE12F_FF1E,
                0xE3A0_0001,
                0xE12F_FF1E,
            ],
        )
        .rom();
    let options = AnalysisOptions {
        max_blocks_per_root: 1,
        ..AnalysisOptions::default()
    };
    let analysis = analyze(&rom, &options);
    let entry = analysis.function_at(CODE_BASE).expect("entry");
    assert_eq!(
        entry.blocks.len(),
        1,
        "the bound stops after the first block"
    );
    assert!(
        analysis
            .warnings()
            .iter()
            .any(|warning| warning.message.contains("max_blocks_per_root"))
    );
}
