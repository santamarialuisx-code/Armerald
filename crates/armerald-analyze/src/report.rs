//! The vocabulary the analyzer reports with, and the serialisable report it produces.
//!
//! The report types are deliberately separate from the analysis graph in [`crate`]: the
//! graph is what `armerald-codegen` consumes (typed instructions, edges, register
//! provenance), while the report is a stable, human- and tool-readable summary with a
//! schema of its own (`symbols.json`). Keeping the two apart means the emitter can gain
//! fields without changing the on-disk format, and the on-disk format can stay small
//! enough to diff.
//!
//! Every collection in a report is sorted, so two runs over the same image with the same
//! options produce byte-identical output.

use armerald_arm::Mode;
use serde::Serialize;

use crate::Analysis;

/// How a byte range of the cartridge was classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Classification {
    /// Reached by recursive descent and decoded without ambiguity.
    Code,
    /// Reached by recursive descent but the bytes do not decode as ARMv4T: either the
    /// traversal followed a bad pointer or the range is data embedded in a code path.
    Suspect,
    /// Known data: literal pools, words the code loads from the cartridge, the header.
    Data,
    /// Not visited at all; the coverage report counts these as unclassified.
    Unknown,
    /// Copied out of the ROM at runtime and executed elsewhere.
    CopiedCode,
}

impl Classification {
    /// The label used in reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Suspect => "suspect",
            Self::Data => "data",
            Self::Unknown => "unknown",
            Self::CopiedCode => "copied-code",
        }
    }
}

/// Instruction-set state, as reported.
///
/// A local mirror of [`armerald_arm::Mode`] so that the JSON schema does not depend on a
/// decoder type and can gain a variant without touching the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstructionSet {
    /// 32-bit ARM state.
    Arm,
    /// 16-bit Thumb state.
    Thumb,
}

impl From<Mode> for InstructionSet {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Arm => Self::Arm,
            Mode::Thumb => Self::Thumb,
        }
    }
}

impl InstructionSet {
    /// The lowercase name used on the command line and in reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Arm => "arm",
            Self::Thumb => "thumb",
        }
    }
}

/// Why a function was queued for analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum DiscoverySource {
    /// The ARM branch at `0x08000000`, the word the CPU fetches first.
    HeaderBranch,
    /// The branch target recorded in the cartridge header (`0x08000204`).
    EntryPoint,
    /// A direct `bl` target.
    Call,
    /// A resolved indirect jump (`bx rN`, `ldr pc, …`) used as a tail call.
    IndirectJump,
    /// The handler pointer the startup code writes to `0x03007FFC`.
    InterruptHandler,
    /// A cartridge code pointer stored into writable RAM (a callback or handler).
    PointerStore,
    /// A literal-pool value that points into the cartridge (opt-in).
    LiteralPointer,
    /// A scanned pointer table entry (opt-in).
    PointerTable,
}

impl DiscoverySource {
    /// The label used in reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HeaderBranch => "header-branch",
            Self::EntryPoint => "entry-point",
            Self::Call => "call",
            Self::IndirectJump => "indirect-jump",
            Self::InterruptHandler => "interrupt-handler",
            Self::PointerStore => "pointer-store",
            Self::LiteralPointer => "literal-pointer",
            Self::PointerTable => "pointer-table",
        }
    }
}

/// Why a destination could not be followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnresolvedKind {
    /// `bx rN` / `mov pc, rN` with no provable value.
    IndirectBranch,
    /// A call through a register with no provable value.
    IndirectCall,
    /// A jump-table entry that does not decode or points outside the image.
    JumpTable,
    /// The destination is not inside the cartridge image (RAM, I/O, BIOS, …).
    OutsideImage,
    /// A queued function entry whose bytes do not decode as ARMv4T.
    RejectedSeed,
    /// The target lies inside an already analysed instruction.
    InsideFunction,
    /// Two entries disagree about whether an address is ARM or Thumb.
    ModeConflict,
    /// The traversal reached bytes that are not a legal ARMv4T encoding.
    UndefinedEncoding,
}

impl UnresolvedKind {
    /// The kebab-case label used in reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IndirectBranch => "indirect-branch",
            Self::IndirectCall => "indirect-call",
            Self::JumpTable => "jump-table",
            Self::OutsideImage => "outside-image",
            Self::RejectedSeed => "rejected-seed",
            Self::InsideFunction => "inside-function",
            Self::ModeConflict => "mode-conflict",
            Self::UndefinedEncoding => "undefined-encoding",
        }
    }

    /// A stable order for equal addresses.
    const fn rank(self) -> u8 {
        match self {
            Self::UndefinedEncoding => 0,
            Self::IndirectBranch => 1,
            Self::IndirectCall => 2,
            Self::JumpTable => 3,
            Self::OutsideImage => 4,
            Self::RejectedSeed => 5,
            Self::InsideFunction => 6,
            Self::ModeConflict => 7,
        }
    }
}

impl Serialize for UnresolvedKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// The whole `symbols.json` document.
#[derive(Debug, Serialize)]
pub struct AnalysisReport {
    /// Schema version of this document. Bumped when a backwards-incompatible field
    /// changes; additive fields do not bump it.
    pub format: u32,
    /// The tool that produced the file.
    pub generator: GeneratorReport,
    /// Identity of the analysed image.
    pub rom: RomReport,
    /// Options the analysis ran with, so a result can be reproduced.
    pub options: OptionsReport,
    /// Byte-level classification totals.
    pub coverage: CoverageReport,
    /// Discovered functions, ordered by address.
    pub functions: Vec<FunctionReport>,
    /// Named data addresses from the symbol overlay, ordered by address.
    pub data_symbols: Vec<DataSymbolReport>,
    /// Free-form notes from the symbol overlay, ordered by address.
    pub comments: Vec<CommentReport>,
    /// Destinations the traversal could not resolve, ordered by address.
    pub unresolved: Vec<UnresolvedReport>,
    /// Code blobs the game copies into RAM before running them, ordered by source.
    pub copied_regions: Vec<CopyReport>,
    /// Diagnostics that are not tied to a single destination, ordered by address.
    pub warnings: Vec<WarningReport>,
    /// What the symbol overlay contributed, when one was loaded.
    pub overlay: Option<OverlayReport>,
}

/// Producer identity.
#[derive(Debug, Serialize)]
pub struct GeneratorReport {
    /// Crate name.
    pub name: String,
    /// Crate version.
    pub version: String,
}

/// Identity of the analysed cartridge.
#[derive(Debug, Serialize)]
pub struct RomReport {
    /// Path the image was read from.
    pub path: String,
    /// SHA-1, lowercase hexadecimal.
    pub sha1: String,
    /// Internal game title.
    pub title: String,
    /// Four-character game code.
    pub game_code: String,
    /// Image size in bytes.
    pub size_bytes: usize,
    /// Absolute GBA address of the reset entry point.
    pub entry_point: u32,
    /// The entry point as a `0x` string.
    pub entry_point_hex: String,
}

/// Options the analysis ran with.
#[derive(Debug, Serialize)]
pub struct OptionsReport {
    /// Bound on basic blocks per root.
    pub max_blocks_per_root: usize,
    /// Whether `add pc, pc, rN, lsl #2`-style tables were resolved.
    pub resolve_jump_tables: bool,
    /// Whether code pointers found in literal pools seeded functions.
    pub follow_literal_function_pointers: bool,
    /// Whether ambiguous weak seeds were rejected in favour of data.
    pub prefer_data_when_ambiguous: bool,
    /// Whether pointer tables in otherwise unclassified data were scanned.
    pub scan_pointer_tables: bool,
}

/// Byte-level classification totals.
#[derive(Debug, Serialize)]
pub struct CoverageReport {
    /// Total image size.
    pub total_bytes: usize,
    /// Bytes that hold decoded, reachable instructions.
    pub code_bytes: usize,
    /// Bytes that hold known data.
    pub data_bytes: usize,
    /// Bytes on a reachable path that do not decode.
    pub suspect_bytes: usize,
    /// Bytes that are code but are executed from RAM after a copy.
    pub copied_code_bytes: usize,
    /// Bytes the traversal never touched.
    pub unknown_bytes: usize,
    /// `code + data + copied_code`.
    pub classified_bytes: usize,
    /// `code / total`, in percent, rounded to two decimals.
    pub code_percent: f64,
    /// `classified / total`, in percent, rounded to two decimals.
    pub classified_percent: f64,
    /// `code / classified`, in percent, rounded to two decimals (`0` when nothing was
    /// classified).
    pub code_percent_of_classified: f64,
    /// Per-64-KiB-bank breakdown, one entry per bank that has any classified byte.
    pub banks: Vec<BankReport>,
}

/// Classification totals for one 64 KiB bank of the cartridge.
#[derive(Debug, Serialize)]
pub struct BankReport {
    /// Absolute address of the bank start.
    pub start: u32,
    /// The bank start as a `0x` string.
    pub start_hex: String,
    /// Code bytes in the bank.
    pub code_bytes: usize,
    /// Data bytes in the bank.
    pub data_bytes: usize,
    /// Suspect bytes in the bank.
    pub suspect_bytes: usize,
    /// Copied-code bytes in the bank.
    pub copied_code_bytes: usize,
    /// Unclassified bytes in the bank.
    pub unknown_bytes: usize,
}

/// One discovered function.
#[derive(Debug, Serialize)]
pub struct FunctionReport {
    /// Absolute entry address (Thumb bit 0 cleared).
    pub address: u32,
    /// The entry address as a `0x` string.
    pub address_hex: String,
    /// Instruction set state at the entry.
    pub mode: InstructionSet,
    /// Name used in generated code: the overlay name when one exists.
    pub name: String,
    /// Address-derived name (`sub_08000204`).
    pub generated_name: String,
    /// How the function was discovered.
    pub source: DiscoverySource,
    /// Extent in bytes, from the lowest block start to the highest instruction end.
    pub size: u32,
    /// Number of basic blocks.
    pub blocks: u32,
    /// Number of decoded instructions.
    pub instructions: u32,
    /// Direct call targets, sorted and deduplicated.
    pub calls: Vec<u32>,
    /// Overlay comments attached to the entry address.
    pub comments: Vec<String>,
}

/// One named data address from the symbol overlay.
#[derive(Debug, Serialize)]
pub struct DataSymbolReport {
    /// Absolute address.
    pub address: u32,
    /// The address as a `0x` string.
    pub address_hex: String,
    /// Overlay name.
    pub name: String,
    /// How the byte at `address` is currently classified.
    pub classification: Classification,
    /// Overlay comment, when the address also has one.
    pub comment: Option<String>,
}

/// One free-form overlay comment.
#[derive(Debug, Serialize)]
pub struct CommentReport {
    /// Absolute address the comment is attached to.
    pub address: u32,
    /// The address as a `0x` string.
    pub address_hex: String,
    /// Comment text.
    pub text: String,
}

/// One destination the traversal could not resolve.
#[derive(Debug, Serialize)]
pub struct UnresolvedReport {
    /// Address of the instruction (or queued entry) that needs the destination.
    pub address: u32,
    /// The address as a `0x` string.
    pub address_hex: String,
    /// Entry address of the containing function, when known.
    pub function_address: Option<u32>,
    /// Name of the containing function, when known.
    pub function: Option<String>,
    /// Why the destination is unresolved.
    pub kind: UnresolvedKind,
    /// Human-readable detail (usually the disassembly of the instruction).
    pub detail: String,
}

/// One code blob copied into RAM before execution.
#[derive(Debug, Serialize)]
pub struct CopyReport {
    /// Source address in the cartridge.
    pub source: u32,
    /// Source address as a `0x` string.
    pub source_hex: String,
    /// Destination address in RAM.
    pub destination: u32,
    /// Destination address as a `0x` string.
    pub destination_hex: String,
    /// Approximate length in bytes, from the constant length argument.
    pub length: usize,
    /// Address of the instruction that performs the copy.
    pub site: u32,
    /// The copy site as a `0x` string.
    pub site_hex: String,
}

/// A diagnostic that is not tied to a single destination.
#[derive(Debug, Serialize)]
pub struct WarningReport {
    /// Address the warning refers to, when it has one.
    pub address: Option<u32>,
    /// The address as a `0x` string, when it has one.
    pub address_hex: Option<String>,
    /// Human-readable message.
    pub message: String,
}

/// What the symbol overlay contributed.
#[derive(Debug, Serialize)]
pub struct OverlayReport {
    /// Path the overlay was read from.
    pub path: String,
    /// Number of function names applied.
    pub functions: usize,
    /// Number of data labels applied.
    pub data: usize,
    /// Number of comments applied.
    pub comments: usize,
    /// Overlay-level diagnostics (unknown keys, revision mismatch, …).
    pub warnings: Vec<String>,
}

impl AnalysisReport {
    /// Serialises the report as pretty JSON with a trailing newline.
    ///
    /// # Errors
    ///
    /// Propagates [`serde_json::Error`]; serialisation of these types cannot fail in
    /// practice, but the caller still has to handle the possibility.
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }
}

/// Renders the coverage report (the human-readable half of `armerald analyze`).
#[must_use]
pub fn coverage_markdown(
    analysis: &Analysis,
    rom_path: &str,
    overlay_path: Option<&str>,
) -> String {
    let report = analysis.report(rom_path, overlay_path);
    let mut out = String::new();

    out.push_str("# Static analysis coverage\n\n");
    out.push_str(
        "Generated by `armerald analyze`. The output is deterministic: the same image and\n\
         the same options produce the same file.\n\n",
    );

    out.push_str("| Property | Value |\n| --- | --- |\n");
    out.push_str(&format!("| Cartridge | `{}` |\n", report.rom.path));
    out.push_str(&format!("| SHA-1 | `{}` |\n", report.rom.sha1));
    out.push_str(&format!(
        "| Size | {} bytes ({}) |\n",
        count(report.rom.size_bytes),
        human_size(report.rom.size_bytes)
    ));
    out.push_str(&format!(
        "| Game | {} ({}) |\n",
        report.rom.title, report.rom.game_code
    ));
    out.push_str(&format!(
        "| Entry point | `{}` |\n",
        report.rom.entry_point_hex
    ));
    out.push_str(&format!(
        "| Symbol overlay | {} |\n",
        match overlay_path {
            Some(path) => format!("`{path}`"),
            None => "none".to_owned(),
        }
    ));

    // --- coverage ---------------------------------------------------------
    out.push_str("\n## Coverage\n\n");
    out.push_str("| Class | Bytes | Share of ROM |\n| --- | ---: | ---: |\n");
    let coverage = &report.coverage;
    for (label, bytes) in [
        ("Code", coverage.code_bytes),
        ("Data", coverage.data_bytes),
        ("Code copied to RAM", coverage.copied_code_bytes),
        ("Suspect", coverage.suspect_bytes),
        ("Unclassified", coverage.unknown_bytes),
    ] {
        out.push_str(&format!(
            "| {label} | {} | {} % |\n",
            count(bytes),
            percent(bytes, coverage.total_bytes)
        ));
    }
    out.push_str(&format!(
        "| **Classified** (code + data + copied) | {} | {} % |\n",
        count(coverage.classified_bytes),
        coverage.classified_percent
    ));

    out.push_str(
        "\n\"Code\" means an instruction decoded from a reachable address. \"Data\" means a\n\
         literal-pool word, a word the code reads from the cartridge, or the header.\n\
         \"Suspect\" is a reachable address that is not a legal ARMv4T encoding.\n\
         \"Unclassified\" is everything the traversal never touched; it is reported as\n\
         unknown instead of being guessed.\n",
    );

    // --- functions --------------------------------------------------------
    out.push_str("\n## Functions\n\n");
    let functions = &report.functions;
    let arm = functions
        .iter()
        .filter(|function| function.mode == InstructionSet::Arm)
        .count();
    let thumb = functions.len() - arm;
    let instructions: usize = functions
        .iter()
        .map(|function| function.instructions as usize)
        .sum();
    let calls: usize = functions.iter().map(|function| function.calls.len()).sum();
    out.push_str(&format!(
        "{} functions ({} ARM, {} Thumb) hold {} instructions and {} distinct direct calls.\n\n",
        count(functions.len()),
        count(arm),
        count(thumb),
        count(instructions),
        count(calls)
    ));

    let mut largest: Vec<&FunctionReport> = functions.iter().collect();
    largest.sort_by(|left, right| {
        right
            .size
            .cmp(&left.size)
            .then_with(|| left.address.cmp(&right.address))
    });
    if !largest.is_empty() {
        out.push_str("Largest functions:\n\n");
        out.push_str(
            "| Address | Mode | Name | Size | Blocks |\n| --- | --- | --- | ---: | ---: |\n",
        );
        for function in largest.iter().take(20) {
            out.push_str(&format!(
                "| `{}` | {} | `{}` | {} | {} |\n",
                function.address_hex,
                function.mode.as_str(),
                function.name,
                count(function.size as usize),
                count(function.blocks as usize)
            ));
        }
        out.push('\n');
    }

    // --- bank distribution ------------------------------------------------
    if !coverage.banks.is_empty() {
        out.push_str("## Code distribution by 64 KiB bank\n\n");
        out.push_str("| Bank | Code | Data | Suspect | Copied | Unclassified |\n");
        out.push_str("| --- | ---: | ---: | ---: | ---: | ---: |\n");
        for bank in &coverage.banks {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} |\n",
                bank.start_hex,
                count(bank.code_bytes),
                count(bank.data_bytes),
                count(bank.suspect_bytes),
                count(bank.copied_code_bytes),
                count(bank.unknown_bytes)
            ));
        }
        out.push('\n');
    }

    // --- unresolved -------------------------------------------------------
    out.push_str("## Unresolved destinations\n\n");
    if report.unresolved.is_empty() {
        out.push_str("None: every destination the traversal reached was resolved.\n");
    } else {
        let mut by_kind: Vec<(UnresolvedKind, usize)> = Vec::new();
        for unresolved in &report.unresolved {
            match by_kind
                .iter_mut()
                .find(|(kind, _)| *kind == unresolved.kind)
            {
                Some((_, total)) => *total += 1,
                None => by_kind.push((unresolved.kind, 1)),
            }
        }
        by_kind.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.rank_cmp(right.0)));
        out.push_str(&format!(
            "{} destinations. By kind:\n\n",
            count(report.unresolved.len())
        ));
        for (kind, total) in by_kind {
            out.push_str(&format!("* `{}`: {}\n", kind.as_str(), count(total)));
        }
        out.push_str(
            "\nThese are the holes the runtime dispatcher or the interpreter fallback has to\n\
             cover. They are listed in full; none is silently dropped.\n\n",
        );
        out.push_str("| Address | Function | Kind | Detail |\n| --- | --- | --- | --- |\n");
        for unresolved in &report.unresolved {
            out.push_str(&format!(
                "| `{}` | {} | `{}` | {} |\n",
                unresolved.address_hex,
                match (&unresolved.function, unresolved.function_address) {
                    (Some(name), Some(address)) => format!("`{name}` (`{address:#010X}`)"),
                    _ => "—".to_owned(),
                },
                unresolved.kind.as_str(),
                escape_markdown(&unresolved.detail)
            ));
        }
    }

    // --- copies -----------------------------------------------------------
    out.push_str("\n## Code copied to RAM\n\n");
    if report.copied_regions.is_empty() {
        out.push_str(
            "None detected. Only `CpuSet`/`CpuFastSet` calls whose source, destination and\n\
             length are all constants in the same block are detected; dynamic copies are\n\
             invisible to a static pass and stay in the unresolved list at their call site.\n",
        );
    } else {
        out.push_str(
            "`CpuSet`/`CpuFastSet` calls with constant arguments copy cartridge bytes into\n\
             IWRAM/EWRAM before executing them. The source ranges are counted as\n\
             `copied-code` rather than `code`; blob recovery is scheduled for code\n\
             generation, which recompiles them at their destination.\n\n",
        );
        out.push_str("| Source | Destination | Length | Copy site |\n| --- | --- | ---: | --- |\n");
        for copy in &report.copied_regions {
            out.push_str(&format!(
                "| `{}` | `{}` | {} bytes | `{}` |\n",
                copy.source_hex,
                copy.destination_hex,
                count(copy.length),
                copy.site_hex
            ));
        }
    }

    // --- data symbols -----------------------------------------------------
    if !report.data_symbols.is_empty() {
        out.push_str("\n## Named data\n\n");
        out.push_str("| Address | Name | Classification | Comment |\n");
        out.push_str("| --- | --- | --- | --- |\n");
        for symbol in &report.data_symbols {
            out.push_str(&format!(
                "| `{}` | `{}` | `{}` | {} |\n",
                symbol.address_hex,
                symbol.name,
                symbol.classification.as_str(),
                symbol.comment.as_deref().unwrap_or("—")
            ));
        }
    }

    // --- warnings ---------------------------------------------------------
    out.push_str("\n## Warnings\n\n");
    if report.warnings.is_empty() {
        out.push_str("None.\n");
    } else {
        for warning in &report.warnings {
            match &warning.address_hex {
                Some(address) => {
                    out.push_str(&format!("* `{address}`: {}\n", warning.message));
                }
                None => out.push_str(&format!("* {}\n", warning.message)),
            }
        }
    }

    // --- method -----------------------------------------------------------
    out.push_str("\n## Method and limits\n\n");
    out.push_str(
        r#"* Roots: the ARM branch at `0x08000000`, the header entry point, every direct `bl`
  target, IRQ handler pointers written to `0x03007FFC`, resolved constant `bx`/`ldr pc`
  tail calls, code pointers stored into writable RAM (callbacks and task functions),
  literal-pool code pointers, and function-pointer tables found in data the discovered code
  references. The speculative roots (disabled by `--no-pointer-tables` and
  `--no-literal-pointers`) only make a function when the candidate decodes as real ARMv4T
  code: unconditional first instruction, no reserved encoding, a plausible prologue
  boundary, and a memory access or branch instead of an endless run of shifts.
* ARM jump tables are resolved from `add pc, pc, rN, lsl #2` (a table of branch
  instructions) and `ldr pc, [pc, rN, lsl #2]` (a table of absolute pointers).
* ARM/Thumb state is taken from bit 0 of `bx` targets; `ldr pc`/`mov pc` do not switch
  instruction set, because the ARM7TDMI does not either.
* Data-vs-code: literal-pool words, table words and words the code loads from the cartridge
  are data; a reachable range that does not decode is suspect and is never emitted as code.
  Zero padding is classified as data.
* Thumb-1 switch tables that index a table through a register are reported as unresolved
  indirect jumps; the index range is not statically knowable, and no speculative decoding
  is attempted.
* Code copied to RAM is detected for `CpuSet`/`CpuFastSet` calls whose arguments are
  constants in the same block. DMA- or loop-driven copies are not detected; blob recovery
  is scheduled for code generation.
"#,
    );

    out
}

impl UnresolvedKind {
    /// Orders two kinds for the by-kind summary.
    fn rank_cmp(self, other: Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

/// Formats a count with thin grouping spaces (`1 234 567`).
#[must_use]
pub fn count(value: usize) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(' ');
        }
        grouped.push(digit);
    }
    grouped
}

/// Formats a percentage with two decimals; `0.00` when the denominator is zero.
#[must_use]
pub fn percent(part: usize, total: usize) -> String {
    if total == 0 {
        "0.00".to_owned()
    } else {
        format!("{:.2}", part as f64 * 100.0 / total as f64)
    }
}

/// Renders a byte count the way the rest of the project does (`16 MiB`).
#[must_use]
pub fn human_size(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;
    if bytes >= MIB && bytes % MIB == 0 {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes % KIB == 0 {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// Escapes the pipe character so a value cannot break out of a Markdown table cell.
fn escape_markdown(text: &str) -> String {
    text.replace('|', "\\|")
}
