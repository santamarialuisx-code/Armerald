//! The analysis pass: recursive descent, basic blocks, function discovery, coverage.
//!
//! The engine walks the cartridge from a handful of roots and follows every control-flow
//! edge it can prove. It never guesses: an encoding that is not ARMv4T stops the walk and
//! is reported, and a destination that is not statically knowable is recorded instead of
//! being invented. The result is a graph (`functions` + `blocks`) for code generation plus
//! a byte-level classification used by the coverage report.
//!
//! Determinism is a hard requirement: seeds are processed in insertion order, every output
//! collection is sorted, and no hash iteration order leaks into the result.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use armerald_arm::{
    Addressing, AluOp, BlockTransfer, Condition, DataProcessing, HalfwordKind, HalfwordOffset,
    HalfwordTransfer, Instruction, Mode, Op, Operand2, Reg, ShiftAmount, ShiftKind, SingleTransfer,
    decode,
};
use armerald_core::{ROM_BASE, Rom};

use crate::AnalysisOptions;
use crate::report::{
    AnalysisReport, BankReport, Classification, CommentReport, CopyReport, CoverageReport,
    DataSymbolReport, DiscoverySource, FunctionReport, GeneratorReport, OptionsReport,
    OverlayReport, RomReport, UnresolvedKind, UnresolvedReport, WarningReport,
};

/// Class byte values; kept as a flat array so one 16 MiB image costs 16 MiB of state.
const UNKNOWN: u8 = 0;
const CODE: u8 = 1;
const DATA: u8 = 2;
const SUSPECT: u8 = 3;
const COPIED: u8 = 4;

/// Upper bound on one basic block; a straight-line run this long is already pathological.
const MAX_INSTRUCTIONS_PER_BLOCK: usize = 4096;
/// Upper bound on a jump table, so a valid-looking run of branches cannot eat the image.
const MAX_JUMP_TABLE_ENTRIES: u32 = 1024;
/// Upper bound on a function-pointer table expanded from a literal reference.
const MAX_POINTER_TABLE_ENTRIES: u32 = 4096;
/// How far a weak seed is followed to decide whether it looks like code.
const WEAK_SEED_LOOKAHEAD: usize = 32;
/// Size of the coverage banks reported per cartridge chunk.
const BANK_SIZE: usize = 64 * 1024;
/// IWRAM window; a copy here is treated as a candidate code copy.
const IWRAM_START: u32 = 0x0300_0000;
const IWRAM_END: u32 = 0x0300_7FFF;
/// EWRAM window.
const EWRAM_START: u32 = 0x0200_0000;
const EWRAM_END: u32 = 0x0203_FFFF;
/// Where the BIOS reads the user IRQ handler pointer.
const IRQ_HANDLER_POINTER: u32 = 0x0300_7FFC;

/// Instruction-set alignment in bytes.
const fn alignment(mode: Mode) -> u32 {
    match mode {
        Mode::Arm => 4,
        Mode::Thumb => 2,
    }
}

/// The value the CPU reads as `pc` for a given instruction address (pipeline offset).
const fn pc_value(address: u32, mode: Mode) -> u32 {
    match mode {
        Mode::Arm => address.wrapping_add(8),
        // Thumb PC-relative operands are word-aligned before the offset is applied.
        Mode::Thumb => address.wrapping_add(4) & !3,
    }
}

/// Maps the three cartridge mirrors (`0x08`, `0x0A`, `0x0C`) onto `0x08`.
fn normalize_rom_address(address: u32) -> Option<u32> {
    match address {
        0x0800_0000..=0x0DFF_FFFF => Some(0x0800_0000 | (address & 0x01FF_FFFF)),
        _ => None,
    }
}

/// Decodes a cartridge word as a code pointer: bit 0 selects Thumb, as `bx` does.
fn code_pointer(word: u32) -> Option<(u32, Mode)> {
    let mode = if word & 1 != 0 {
        Mode::Thumb
    } else {
        Mode::Arm
    };
    let target = normalize_rom_address(word & !1)?;
    if target % alignment(mode) != 0 {
        return None;
    }
    Some((target, mode))
}

/// Evidence strength of a discovery source.
///
/// Only used to pick the source when the same address is discovered more than once, so a
/// resolved jump is not demoted to a speculative literal pointer.
const fn priority(source: DiscoverySource) -> u8 {
    match source {
        DiscoverySource::EntryPoint | DiscoverySource::HeaderBranch => 4,
        DiscoverySource::Call | DiscoverySource::InterruptHandler => 3,
        DiscoverySource::IndirectJump | DiscoverySource::PointerStore => 2,
        DiscoverySource::PointerTable => 1,
        DiscoverySource::LiteralPointer => 0,
    }
}

/// Reads a little-endian word from the cartridge, following addresses in any ROM mirror.
fn read_word(rom: &Rom, address: u32) -> Option<u32> {
    let offset = rom.offset_of(normalize_rom_address(address)?)?;
    rom.read_u32(offset)
}

/// Reads a little-endian halfword from the cartridge.
fn read_halfword(rom: &Rom, address: u32) -> Option<u16> {
    let offset = rom.offset_of(normalize_rom_address(address)?)?;
    rom.read_u16(offset)
}

/// Reads a byte from the cartridge.
fn read_byte(rom: &Rom, address: u32) -> Option<u8> {
    let offset = rom.offset_of(normalize_rom_address(address)?)?;
    rom.bytes().get(offset).copied()
}

/// Whether `address` is inside EWRAM or IWRAM, the two writable code-capable regions.
const fn in_writable_ram(address: u32) -> bool {
    matches!(address, EWRAM_START..=EWRAM_END | IWRAM_START..=IWRAM_END)
}

/// Reads a register as a constant, folding `pc` to its pipeline value.
fn read_known(known: &[Option<u32>; 16], reg: Reg, pc: u32) -> Option<u32> {
    if reg == Reg::PC {
        Some(pc)
    } else {
        known[reg.index()]
    }
}

/// Writes a register constant, invalidating instead when the write is conditional.
fn set_known(known: &mut [Option<u32>; 16], reg: Reg, value: Option<u32>, definite: bool) {
    known[reg.index()] = if definite { value } else { None };
}

/// Applies an immediate shift to a known value; `None` when the carry flag would matter.
fn shifted(value: u32, kind: ShiftKind, amount: u8) -> Option<u32> {
    let amount = u32::from(amount);
    match kind {
        ShiftKind::Lsl => Some(if amount >= 32 { 0 } else { value << amount }),
        ShiftKind::Lsr => Some(if amount >= 32 { 0 } else { value >> amount }),
        ShiftKind::Asr => Some(if amount >= 32 {
            ((value as i32) >> 31) as u32
        } else {
            ((value as i32) >> amount) as u32
        }),
        ShiftKind::Ror => {
            let amount = amount % 32;
            Some(if amount == 0 {
                value
            } else {
                value.rotate_right(amount)
            })
        }
        // `rrx` reads the carry flag, which is not tracked.
        ShiftKind::Rrx => None,
    }
}

/// Evaluates a data-processing instruction from known register values.
fn alu_result(data: &DataProcessing, pc: u32, known: &[Option<u32>; 16]) -> Option<u32> {
    let operand2 = match data.operand2 {
        Operand2::Immediate(value) => Some(value),
        Operand2::Register {
            rm,
            shift: Some(shift),
        } => {
            let value = read_known(known, rm, pc)?;
            match shift.amount {
                ShiftAmount::Immediate(amount) => shifted(value, shift.kind, amount),
                ShiftAmount::Register(_) => None,
            }
        }
        Operand2::Register { rm, shift: None } => read_known(known, rm, pc),
    };

    match data.op {
        AluOp::Mov => operand2,
        AluOp::Mvn => operand2.map(|value| !value),
        AluOp::Add => Some(read_known(known, data.rn, pc)?.wrapping_add(operand2?)),
        AluOp::Sub => Some(read_known(known, data.rn, pc)?.wrapping_sub(operand2?)),
        AluOp::Rsb => Some(operand2?.wrapping_sub(read_known(known, data.rn, pc)?)),
        AluOp::And => Some(read_known(known, data.rn, pc)? & operand2?),
        AluOp::Orr => Some(read_known(known, data.rn, pc)? | operand2?),
        AluOp::Eor => Some(read_known(known, data.rn, pc)? ^ operand2?),
        AluOp::Bic => Some(read_known(known, data.rn, pc)? & !operand2?),
        // Carry-sensitive and flag-only operations: no statically known result.
        _ => None,
    }
}

/// A one-instruction-at-a-time basic block.
#[derive(Debug, Clone)]
pub struct AnalyzedBlock {
    /// Index of the owning function in [`Analysis::functions`].
    pub function: usize,
    /// Absolute address of the first instruction.
    pub address: u32,
    /// Instruction set state.
    pub mode: Mode,
    /// Decoded instructions in execution order.
    pub instructions: Vec<InstructionAt>,
    /// Why the block stopped.
    pub terminator: Terminator,
    /// Edges the block leaves behind (intra-function and calls).
    pub successors: Vec<Successor>,
    /// Direct call sites inside the block.
    pub calls: Vec<CallSite>,
}

/// One instruction of a basic block.
#[derive(Debug, Clone, Copy)]
pub struct InstructionAt {
    /// Absolute address.
    pub address: u32,
    /// Width in bytes (2 or 4).
    pub size: u8,
    /// The decoded instruction.
    pub instruction: Instruction,
}

impl InstructionAt {
    /// One past the last byte of this instruction.
    #[must_use]
    pub const fn end(&self) -> u32 {
        self.address.wrapping_add(self.size as u32)
    }
}

/// Why a basic block stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminator {
    /// An unconditional return: `bx lr`, `pop {pc}`, `mov pc, lr`, `subs pc, lr, #4`.
    Return,
    /// A conditional return: the return happens when the instruction's condition holds,
    /// otherwise execution falls through to the next instruction.
    ConditionalReturn {
        /// Address of the instruction after the conditional return.
        fallthrough: u32,
    },
    /// An unconditional direct branch.
    Branch {
        /// Absolute target.
        target: u32,
    },
    /// A conditional direct branch; both edges are live.
    ConditionalBranch {
        /// Branch-taken target.
        target: u32,
        /// Address of the next instruction.
        fallthrough: u32,
    },
    /// A resolved indirect jump used as a tail call into another function.
    TailCall {
        /// Absolute target (bit 0 cleared).
        target: u32,
    },
    /// An indirect jump whose destination is not statically known.
    Indirect {
        /// Register holding the destination.
        register: Reg,
    },
    /// A resolved jump table.
    JumpTable {
        /// Number of entries followed.
        entries: u32,
    },
    /// The next address already belongs to another block: this one falls through into it.
    Fallthrough,
    /// The walk reached bytes already classified as data.
    DataBoundary,
    /// The walk reached an encoding that is not ARMv4T.
    Undefined {
        /// Raw encoding bits.
        raw: u32,
    },
    /// The walk ran past the end of the cartridge image.
    OutsideImage,
    /// The block hit the 4 096-instruction cap.
    Limit,
}

/// Why an edge exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    /// A direct control transfer inside the function.
    Branch,
    /// The next instruction after a conditional instruction.
    Fallthrough,
    /// A direct call (`bl`).
    Call,
    /// A resolved indirect jump into another function.
    TailCall,
    /// One entry of a resolved jump table.
    JumpTable,
}

/// A control-flow edge leaving a block.
#[derive(Debug, Clone, Copy)]
pub struct Successor {
    /// Absolute destination address.
    pub address: u32,
    /// Instruction set state at the destination.
    pub mode: Mode,
    /// Why the edge exists.
    pub kind: EdgeKind,
}

/// A direct call site inside a block.
#[derive(Debug, Clone, Copy)]
pub struct CallSite {
    /// Address of the `bl`.
    pub address: u32,
    /// Absolute call target.
    pub target: u32,
}

/// A discovered function.
#[derive(Debug, Clone)]
pub struct AnalyzedFunction {
    /// Entry address (Thumb bit 0 cleared).
    pub address: u32,
    /// Instruction set state at the entry.
    pub mode: Mode,
    /// Address-derived name (`sub_08000204`).
    pub generated_name: String,
    /// Overlay name, when one was applied.
    pub name: Option<String>,
    /// How the function was discovered.
    pub source: DiscoverySource,
    /// Basic blocks, in discovery order.
    pub blocks: Vec<usize>,
    /// Distinct direct call targets, sorted by address.
    pub calls: Vec<u32>,
    /// Number of decoded instructions.
    pub instruction_count: usize,
    /// Lowest block address.
    pub span_start: u32,
    /// One past the highest instruction.
    pub span_end: u32,
}

impl AnalyzedFunction {
    /// The name generated code should use.
    #[must_use]
    pub fn symbol(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.generated_name)
    }

    /// Extent of the function in bytes.
    #[must_use]
    pub fn size(&self) -> u32 {
        self.span_end.saturating_sub(self.span_start)
    }
}

/// A destination the traversal could not follow.
#[derive(Debug, Clone)]
pub struct Unresolved {
    /// Address of the instruction (or queued entry) that needs the destination.
    pub address: u32,
    /// Entry address of the containing function, when known.
    pub function_address: Option<u32>,
    /// Why it is unresolved.
    pub kind: UnresolvedKind,
    /// Human-readable detail.
    pub detail: String,
}

/// A diagnostic that is not tied to a single destination.
#[derive(Debug, Clone)]
pub struct Warning {
    /// Address the warning refers to, when it has one.
    pub address: Option<u32>,
    /// Message.
    pub message: String,
}

/// A code blob the game copies into RAM before executing it.
#[derive(Debug, Clone, Copy)]
pub struct CopiedRegion {
    /// Source address in the cartridge.
    pub source: u32,
    /// Destination address in RAM.
    pub destination: u32,
    /// Approximate length in bytes.
    pub length: usize,
    /// Address of the copying instruction.
    pub site: u32,
}

/// A named data address from the symbol overlay.
#[derive(Debug, Clone)]
pub struct DataSymbol {
    /// Absolute address.
    pub address: u32,
    /// Overlay name.
    pub name: String,
}

/// Byte-level classification totals.
#[derive(Debug, Clone, Copy, Default)]
pub struct Coverage {
    /// Total image size in bytes.
    pub total: usize,
    /// Decoded, reachable instruction bytes.
    pub code: usize,
    /// Known data bytes.
    pub data: usize,
    /// Reachable but undecodable bytes.
    pub suspect: usize,
    /// Code copied to RAM (heuristic, see the report).
    pub copied_code: usize,
    /// Never visited bytes.
    pub unknown: usize,
}

impl Coverage {
    /// Bytes with a positive classification (`code + data + copied_code`).
    #[must_use]
    pub const fn classified(&self) -> usize {
        self.code + self.data + self.copied_code
    }
}

/// The result of an analysis run.
#[derive(Debug)]
pub struct Analysis {
    pub(crate) rom_sha1: String,
    pub(crate) rom_title: String,
    pub(crate) rom_game_code: String,
    pub(crate) rom_size: usize,
    pub(crate) entry_point: u32,
    pub(crate) options: AnalysisOptions,
    pub(crate) functions: Vec<AnalyzedFunction>,
    pub(crate) blocks: Vec<AnalyzedBlock>,
    pub(crate) classes: Vec<u8>,
    pub(crate) unresolved: Vec<Unresolved>,
    pub(crate) warnings: Vec<Warning>,
    pub(crate) copies: Vec<CopiedRegion>,
    pub(crate) comments: BTreeMap<u32, Vec<String>>,
    pub(crate) data_symbols: Vec<DataSymbol>,
    pub(crate) overlay: Option<OverlaySummary>,
    pub(crate) overlay_warnings: Vec<String>,
    pub(crate) coverage: Coverage,
}

/// What the overlay contributed, before a report path is known.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OverlaySummary {
    /// Number of function names applied.
    pub(crate) functions: usize,
    /// Number of data names applied.
    pub(crate) data: usize,
    /// Number of comments applied.
    pub(crate) comments: usize,
}

impl Analysis {
    /// Discovered functions, in discovery order.
    #[must_use]
    pub fn functions(&self) -> &[AnalyzedFunction] {
        &self.functions
    }

    /// Basic blocks, in discovery order.
    #[must_use]
    pub fn blocks(&self) -> &[AnalyzedBlock] {
        &self.blocks
    }

    /// Destinations that could not be resolved, sorted by address.
    #[must_use]
    pub fn unresolved(&self) -> &[Unresolved] {
        &self.unresolved
    }

    /// Diagnostics, sorted by address.
    #[must_use]
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Detected copies into writable RAM, sorted by source.
    #[must_use]
    pub fn copies(&self) -> &[CopiedRegion] {
        &self.copies
    }

    /// Overlay comments, keyed by address.
    #[must_use]
    pub fn comments(&self) -> &BTreeMap<u32, Vec<String>> {
        &self.comments
    }

    /// Data labels applied by the overlay, sorted by address.
    #[must_use]
    pub fn data_symbols(&self) -> &[DataSymbol] {
        &self.data_symbols
    }

    /// Diagnostics produced while applying the overlay.
    #[must_use]
    pub fn overlay_warnings(&self) -> &[String] {
        &self.overlay_warnings
    }

    /// Byte classification totals.
    #[must_use]
    pub const fn coverage(&self) -> Coverage {
        self.coverage
    }

    /// The options the analysis ran with.
    #[must_use]
    pub const fn options(&self) -> &AnalysisOptions {
        &self.options
    }

    /// The entry point the header declares.
    #[must_use]
    pub const fn entry_point(&self) -> u32 {
        self.entry_point
    }

    /// SHA-1 of the analysed image, lowercase hexadecimal.
    #[must_use]
    pub fn rom_sha1(&self) -> &str {
        &self.rom_sha1
    }

    /// The classification of one absolute address.
    #[must_use]
    pub fn classification_of(&self, address: u32) -> Option<Classification> {
        let offset = self.rom_offset(address)?;
        Some(match self.classes.get(offset).copied()? {
            CODE => Classification::Code,
            DATA => Classification::Data,
            SUSPECT => Classification::Suspect,
            COPIED => Classification::CopiedCode,
            _ => Classification::Unknown,
        })
    }

    /// The function whose entry is `address`, if any.
    #[must_use]
    pub fn function_at(&self, address: u32) -> Option<&AnalyzedFunction> {
        self.functions
            .iter()
            .find(|function| function.address == address)
    }

    fn rom_offset(&self, address: u32) -> Option<usize> {
        let normalized = normalize_rom_address(address)?;
        let offset = normalized.checked_sub(ROM_BASE)? as usize;
        (offset < self.rom_size).then_some(offset)
    }

    /// Builds the serialisable report; every collection is sorted.
    #[must_use]
    pub fn report(&self, rom_path: &str, overlay_path: Option<&str>) -> AnalysisReport {
        let mut indices: Vec<usize> = (0..self.functions.len()).collect();
        indices.sort_by_key(|&index| self.functions[index].address);

        let functions: Vec<FunctionReport> = indices
            .iter()
            .map(|&index| {
                let function = &self.functions[index];
                FunctionReport {
                    address: function.address,
                    address_hex: format!("{:#010X}", function.address),
                    mode: function.mode.into(),
                    name: function.symbol().to_owned(),
                    generated_name: function.generated_name.clone(),
                    source: function.source,
                    size: function.size(),
                    blocks: u32::try_from(function.blocks.len()).unwrap_or(u32::MAX),
                    instructions: u32::try_from(function.instruction_count).unwrap_or(u32::MAX),
                    calls: function.calls.clone(),
                    comments: self
                        .comments
                        .get(&function.address)
                        .cloned()
                        .unwrap_or_default(),
                }
            })
            .collect();

        let data_symbols = self
            .data_symbols
            .iter()
            .map(|symbol| DataSymbolReport {
                address: symbol.address,
                address_hex: format!("{:#010X}", symbol.address),
                name: symbol.name.clone(),
                classification: self
                    .classification_of(symbol.address)
                    .unwrap_or(Classification::Unknown),
                comment: self
                    .comments
                    .get(&symbol.address)
                    .and_then(|comments| comments.first())
                    .cloned(),
            })
            .collect();

        let comments = self
            .comments
            .iter()
            .flat_map(|(&address, texts)| {
                texts.iter().map(move |text| CommentReport {
                    address,
                    address_hex: format!("{address:#010X}"),
                    text: text.clone(),
                })
            })
            .collect();

        let functions_by_address: HashMap<u32, &AnalyzedFunction> = self
            .functions
            .iter()
            .map(|function| (function.address, function))
            .collect();
        let unresolved = self
            .unresolved
            .iter()
            .map(|unresolved| {
                let function = unresolved
                    .function_address
                    .and_then(|address| functions_by_address.get(&address).copied());
                UnresolvedReport {
                    address: unresolved.address,
                    address_hex: format!("{:#010X}", unresolved.address),
                    function_address: unresolved.function_address,
                    function: function.map(|function| function.symbol().to_owned()),
                    kind: unresolved.kind,
                    detail: unresolved.detail.clone(),
                }
            })
            .collect();

        let copied_regions = self
            .copies
            .iter()
            .map(|copy| CopyReport {
                source: copy.source,
                source_hex: format!("{:#010X}", copy.source),
                destination: copy.destination,
                destination_hex: format!("{:#010X}", copy.destination),
                length: copy.length,
                site: copy.site,
                site_hex: format!("{:#010X}", copy.site),
            })
            .collect();

        let warnings = self
            .warnings
            .iter()
            .map(|warning| WarningReport {
                address: warning.address,
                address_hex: warning.address.map(|address| format!("{address:#010X}")),
                message: warning.message.clone(),
            })
            .collect();

        AnalysisReport {
            format: 1,
            generator: GeneratorReport {
                name: env!("CARGO_PKG_NAME").to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
            rom: RomReport {
                path: rom_path.to_owned(),
                sha1: self.rom_sha1.clone(),
                title: self.rom_title.clone(),
                game_code: self.rom_game_code.clone(),
                size_bytes: self.rom_size,
                entry_point: self.entry_point,
                entry_point_hex: format!("{:#010X}", self.entry_point),
            },
            options: OptionsReport {
                max_blocks_per_root: self.options.max_blocks_per_root,
                resolve_jump_tables: self.options.resolve_jump_tables,
                follow_literal_function_pointers: self.options.follow_literal_function_pointers,
                prefer_data_when_ambiguous: self.options.prefer_data_when_ambiguous,
                scan_pointer_tables: self.options.scan_pointer_tables,
            },
            coverage: self.coverage_report(),
            functions,
            data_symbols,
            comments,
            unresolved,
            copied_regions,
            warnings,
            overlay: overlay_path.map(|path| OverlayReport {
                path: path.to_owned(),
                functions: self.overlay.map(|summary| summary.functions).unwrap_or(0),
                data: self.overlay.map(|summary| summary.data).unwrap_or(0),
                comments: self.overlay.map(|summary| summary.comments).unwrap_or(0),
                warnings: self.overlay_warnings.clone(),
            }),
        }
    }

    /// Serialises the report as pretty JSON with a trailing newline.
    ///
    /// # Errors
    ///
    /// Propagates [`serde_json::Error`].
    pub fn to_json_pretty(
        &self,
        rom_path: &str,
        overlay_path: Option<&str>,
    ) -> Result<String, serde_json::Error> {
        self.report(rom_path, overlay_path).to_json_pretty()
    }

    fn coverage_report(&self) -> CoverageReport {
        let mut coverage = CoverageReport {
            total_bytes: self.coverage.total,
            code_bytes: self.coverage.code,
            data_bytes: self.coverage.data,
            suspect_bytes: self.coverage.suspect,
            copied_code_bytes: self.coverage.copied_code,
            unknown_bytes: self.coverage.unknown,
            classified_bytes: self.coverage.classified(),
            code_percent: 0.0,
            classified_percent: 0.0,
            code_percent_of_classified: 0.0,
            banks: Vec::new(),
        };
        coverage.code_percent = percentage(coverage.code_bytes, coverage.total_bytes);
        coverage.classified_percent = percentage(coverage.classified_bytes, coverage.total_bytes);
        coverage.code_percent_of_classified =
            percentage(coverage.code_bytes, coverage.classified_bytes);

        let mut banks = Vec::new();
        for start in (0..self.classes.len()).step_by(BANK_SIZE) {
            let end = (start + BANK_SIZE).min(self.classes.len());
            let mut bank = BankReport {
                start: ROM_BASE + start as u32,
                start_hex: format!("{:#010X}", ROM_BASE + start as u32),
                code_bytes: 0,
                data_bytes: 0,
                suspect_bytes: 0,
                copied_code_bytes: 0,
                unknown_bytes: 0,
            };
            for &class in &self.classes[start..end] {
                match class {
                    CODE => bank.code_bytes += 1,
                    DATA => bank.data_bytes += 1,
                    SUSPECT => bank.suspect_bytes += 1,
                    COPIED => bank.copied_code_bytes += 1,
                    _ => bank.unknown_bytes += 1,
                }
            }
            if bank.code_bytes + bank.data_bytes + bank.suspect_bytes + bank.copied_code_bytes > 0 {
                banks.push(bank);
            }
        }
        coverage.banks = banks;
        coverage
    }
}

/// Formats a percentage with two decimals, `0.00` for a zero denominator.
fn percentage(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        let value = part as f64 * 100.0 / total as f64;
        (value * 100.0).round() / 100.0
    }
}

/// One queued function entry.
#[derive(Debug, Clone, Copy)]
struct Seed {
    address: u32,
    mode: Mode,
    source: DiscoverySource,
    /// Halfword-aligned Thumb entries are legal for a validated pointer table (`mov pc`
    /// tables store even Thumb targets); for a lone data pointer they are too weak.
    allow_halfword: bool,
}

/// Outcome of checking a queued entry before exploring it.
enum SeedCheck {
    /// The entry decodes and does not overlap earlier work.
    Ok,
    /// The address is inside an already analysed instruction.
    InsideFunction,
    /// The entry is not usable; the reason is recorded as unresolved.
    Rejected(UnresolvedKind, String),
}

/// How a single instruction changes the block walk.
enum Step {
    /// Keep decoding at the next address.
    Continue,
    /// Stop the block.
    Terminate(Terminator),
}

/// The mutable state of one analysis run.
struct Engine<'rom> {
    rom: &'rom Rom,
    options: AnalysisOptions,
    classes: Vec<u8>,
    functions: Vec<AnalyzedFunction>,
    blocks: Vec<AnalyzedBlock>,
    block_at: HashMap<u32, usize>,
    instruction_start: HashMap<u32, usize>,
    function_at: HashMap<u32, usize>,
    scanned_tables: HashSet<u32>,
    scanned_windows: HashSet<u32>,
    seeds: VecDeque<u32>,
    queued: HashMap<u32, Seed>,
    unresolved: HashMap<(u32, UnresolvedKind), Unresolved>,
    warnings: BTreeSet<(u32, String)>,
    copies: BTreeMap<(u32, u32, u32), CopiedRegion>,
    comments: BTreeMap<u32, Vec<String>>,
    data_symbols: Vec<DataSymbol>,
    overlay: Option<OverlaySummary>,
    overlay_warnings: Vec<String>,
}

/// Runs the analysis pass over a validated cartridge image.
#[must_use]
pub fn analyze(rom: &Rom, options: &AnalysisOptions) -> Analysis {
    Engine::new(rom, options.clone()).run()
}

impl<'rom> Engine<'rom> {
    fn new(rom: &'rom Rom, options: AnalysisOptions) -> Self {
        let classes = vec![UNKNOWN; rom.len()];
        let mut engine = Self {
            rom,
            options,
            classes,
            functions: Vec::new(),
            blocks: Vec::new(),
            block_at: HashMap::new(),
            instruction_start: HashMap::new(),
            function_at: HashMap::new(),
            scanned_tables: HashSet::new(),
            scanned_windows: HashSet::new(),
            seeds: VecDeque::new(),
            queued: HashMap::new(),
            unresolved: HashMap::new(),
            warnings: BTreeSet::new(),
            copies: BTreeMap::new(),
            comments: BTreeMap::new(),
            data_symbols: Vec::new(),
            overlay: None,
            overlay_warnings: Vec::new(),
        };
        engine.mark_header();
        engine
    }

    /// The header (`0x04..0xC0`) is metadata and logo artwork, never instructions.
    fn mark_header(&mut self) {
        let end = 0x00C0.min(self.classes.len());
        for class in &mut self.classes[0x0004..end] {
            *class = DATA;
        }
    }

    fn run(mut self) -> Analysis {
        // The entry point is seeded first so that the header branch at 0x08000000, which
        // jumps to it, cannot absorb it into a function of its own.
        let entry_point = self.rom.entry_point();
        self.seed(entry_point, Mode::Arm, DiscoverySource::EntryPoint);
        self.seed(ROM_BASE, Mode::Arm, DiscoverySource::HeaderBranch);

        self.process_seeds();

        self.finish()
    }

    fn process_seeds(&mut self) {
        while let Some(address) = self.seeds.pop_front() {
            let Some(seed) = self.queued.remove(&address) else {
                continue;
            };
            if self.function_at.contains_key(&seed.address) {
                continue;
            }
            let zeros = self.zero_run(seed.address);
            if zeros >= 8 {
                self.mark_data(seed.address, zeros.min(64 * 1024));
                self.push_unresolved(
                    seed.address,
                    None,
                    UnresolvedKind::RejectedSeed,
                    format!("queued entry {:#010X} is zero padding", seed.address),
                );
                continue;
            }
            match self.validate_seed(&seed) {
                SeedCheck::Ok => self.explore(seed),
                SeedCheck::InsideFunction => self.push_unresolved(
                    seed.address,
                    None,
                    UnresolvedKind::InsideFunction,
                    format!(
                        "queued entry {:#010X} lies inside already analysed code",
                        seed.address
                    ),
                ),
                SeedCheck::Rejected(kind, detail) => {
                    self.push_unresolved(seed.address, None, kind, detail);
                }
            }
        }
    }

    /// Queues a function entry. Addresses outside the cartridge are ignored here; the
    /// caller decides whether that is worth reporting.
    ///
    /// When the same address is discovered twice, the stronger evidence wins: a direct
    /// `bl` or a resolved `bx` must not be demoted to a speculative literal pointer just
    /// because the speculative one was queued first.
    fn seed(&mut self, address: u32, mode: Mode, source: DiscoverySource) {
        self.seed_evidence(address, mode, source, false);
    }

    /// Queues an entry, optionally accepting a halfword-aligned Thumb target.
    fn seed_evidence(
        &mut self,
        address: u32,
        mode: Mode,
        source: DiscoverySource,
        allow_halfword: bool,
    ) {
        let Some(normalized) = normalize_rom_address(address) else {
            return;
        };
        if self.function_at.contains_key(&normalized) {
            return;
        }
        if let Some(existing) = self.queued.get_mut(&normalized) {
            existing.allow_halfword |= allow_halfword;
            if priority(source) > priority(existing.source) {
                existing.source = source;
                existing.mode = mode;
            }
            return;
        }
        self.queued.insert(
            normalized,
            Seed {
                address: normalized,
                mode,
                source,
                allow_halfword,
            },
        );
        self.seeds.push_back(normalized);
    }

    fn validate_seed(&self, seed: &Seed) -> SeedCheck {
        let Some(offset) = self.rom.offset_of(seed.address) else {
            return SeedCheck::Rejected(
                UnresolvedKind::OutsideImage,
                format!("entry {:#010X} is outside the cartridge", seed.address),
            );
        };
        if seed.address % alignment(seed.mode) != 0 {
            return SeedCheck::Rejected(
                UnresolvedKind::RejectedSeed,
                format!(
                    "entry {:#010X} is not {}-byte aligned for {} code",
                    seed.address,
                    alignment(seed.mode),
                    seed.mode
                ),
            );
        }
        match self.classes[offset] {
            CODE => return SeedCheck::InsideFunction,
            DATA => {
                return SeedCheck::Rejected(
                    UnresolvedKind::RejectedSeed,
                    format!("entry {:#010X} is already classified as data", seed.address),
                );
            }
            COPIED => {
                return SeedCheck::Rejected(
                    UnresolvedKind::RejectedSeed,
                    format!(
                        "entry {:#010X} is inside a range copied to RAM",
                        seed.address
                    ),
                );
            }
            SUSPECT => {
                return SeedCheck::Rejected(
                    UnresolvedKind::RejectedSeed,
                    format!("entry {:#010X} is suspect data", seed.address),
                );
            }
            _ => {}
        }

        let Some(decoded) = self.decode_at(seed.address, seed.mode) else {
            return SeedCheck::Rejected(
                UnresolvedKind::OutsideImage,
                format!("entry {:#010X} is truncated", seed.address),
            );
        };
        if decoded.instruction.condition == Condition::Nv || decoded.instruction.is_undefined() {
            return SeedCheck::Rejected(
                UnresolvedKind::RejectedSeed,
                format!(
                    "entry {:#010X} does not decode as ARMv4T ({})",
                    seed.address, decoded.instruction
                ),
            );
        }

        let weak = matches!(
            seed.source,
            DiscoverySource::LiteralPointer | DiscoverySource::PointerTable
        );
        if weak && !seed.allow_halfword && seed.address % 4 != 0 {
            // Compilers align function entries to words even in Thumb code; a halfword
            // address found inside a data structure is far more often table data.
            return SeedCheck::Rejected(
                UnresolvedKind::RejectedSeed,
                format!(
                    "candidate {:#010X} is only halfword aligned; function entries are \
                     word aligned",
                    seed.address
                ),
            );
        }
        if weak
            && self.options.prefer_data_when_ambiguous
            && !self.plausible_entry(seed.address, seed.mode)
        {
            return SeedCheck::Rejected(
                UnresolvedKind::RejectedSeed,
                format!(
                    "candidate {:#010X} does not look like a function: no terminator or \
                     undecodable instruction within {WEAK_SEED_LOOKAHEAD} instructions, and \
                     no function boundary before it",
                    seed.address
                ),
            );
        }

        SeedCheck::Ok
    }

    /// Whether a weak candidate is plausible code.
    ///
    /// Two independent signals: the run reaches a trusted terminator quickly (a short
    /// function), or the address starts right after another function's return/padding and
    /// the first dozen instructions decode cleanly (a longer function).
    fn plausible_entry(&self, address: u32, mode: Mode) -> bool {
        let Some((raw, length)) = self.read_instruction(address) else {
            return false;
        };
        let Ok(decoded) = decode(mode, &raw[..length], address) else {
            return false;
        };
        // Compiled functions start with an unconditional instruction. Pointer tables
        // decode as ARM words whose condition field is `EQ` (0x08…), so this one check
        // rejects the classic "table mistaken for code" case.
        if decoded.instruction.condition != Condition::Al || decoded.instruction.is_undefined() {
            return false;
        }
        // A function entry never begins by restoring many registers from memory; that is
        // the shape of data tables and of epilogues reached by a bad branch.
        if let Op::BlockTransfer(transfer) = decoded.instruction.op {
            if transfer.load && transfer.base != Reg::SP && transfer.registers.count_ones() >= 3 {
                return false;
            }
        }
        looks_like_code(self.rom, address, mode)
            || (self.plausible_function_start(address, mode)
                && self.decodes_cleanly(address, mode, 12))
    }

    /// Whether the alignment slot before `address` ends an instruction stream.
    fn plausible_function_start(&self, address: u32, mode: Mode) -> bool {
        let step = alignment(mode);
        let Some(previous) = address.checked_sub(step) else {
            return true;
        };
        let Some(offset) = self.rom.offset_of(previous) else {
            return false;
        };
        if matches!(self.classes[offset], DATA | COPIED) {
            return true;
        }
        if self.zero_run(previous) >= step as usize {
            return true;
        }
        let Some((raw, length)) = self.read_instruction(previous) else {
            return false;
        };
        let Ok(decoded) = decode(mode, &raw[..length], previous) else {
            return false;
        };
        if decoded.instruction.condition != Condition::Al || decoded.instruction.is_undefined() {
            return false;
        }
        match decoded.instruction.op {
            Op::Branch { link: false, .. } => true,
            _ => trusted_terminator(&decoded.instruction, previous),
        }
    }

    /// Whether `count` instructions decode without hitting an invalid encoding.
    ///
    /// Also requires at least one instruction that does something observable (a memory
    /// access, a branch, a call, an interrupt). Tables of 16-bit offsets decode as endless
    /// `lsls` instructions; real code does not run 64 instructions without touching memory.
    fn decodes_cleanly(&self, start: u32, mode: Mode, count: usize) -> bool {
        let mut address = start;
        let mut instructions = 0usize;
        let mut always = 0usize;
        let mut events = 0usize;
        for _ in 0..count {
            if address % alignment(mode) != 0 {
                return false;
            }
            let Some((raw, length)) = self.read_instruction(address) else {
                return false;
            };
            let Ok(decoded) = decode(mode, &raw[..length], address) else {
                return false;
            };
            if decoded.instruction.condition == Condition::Nv || decoded.instruction.is_undefined()
            {
                return false;
            }
            instructions += 1;
            if decoded.instruction.condition == Condition::Al {
                always += 1;
            }
            if is_code_event(&decoded.instruction) {
                events += 1;
            }
            if trusted_terminator(&decoded.instruction, address) {
                return arm_condition_share_ok(always, instructions, mode);
            }
            address = address.wrapping_add(u32::from(decoded.size));
        }
        events > 0 && arm_condition_share_ok(always, instructions, mode)
    }

    fn decode_at(&self, address: u32, mode: Mode) -> Option<armerald_arm::Decoded> {
        let offset = self.rom.offset_of(address)?;
        let available = &self.rom.bytes()[offset..];
        let available = &available[..available.len().min(4)];
        decode(mode, available, address).ok()
    }

    /// Reads an instruction word for the block walker without holding a borrow on `self`.
    fn read_instruction(&self, address: u32) -> Option<([u8; 4], usize)> {
        let offset = self.rom.offset_of(address)?;
        let available = self.rom.bytes().get(offset..)?;
        let length = available.len().min(4);
        let mut raw = [0u8; 4];
        raw[..length].copy_from_slice(&available[..length]);
        Some((raw, length))
    }

    fn explore(&mut self, seed: Seed) {
        let function_index = self.functions.len();
        self.functions.push(AnalyzedFunction {
            address: seed.address,
            mode: seed.mode,
            generated_name: format!("sub_{:08X}", seed.address),
            name: None,
            source: seed.source,
            blocks: Vec::new(),
            calls: Vec::new(),
            instruction_count: 0,
            span_start: seed.address,
            span_end: seed.address,
        });
        self.function_at.insert(seed.address, function_index);

        let mut pending: VecDeque<(u32, Mode)> = VecDeque::new();
        let mut seen: HashSet<u32> = HashSet::new();
        pending.push_back((seed.address, seed.mode));
        seen.insert(seed.address);
        let mut built = 0usize;

        while let Some((address, mode)) = pending.pop_front() {
            if built >= self.options.max_blocks_per_root {
                self.warn(
                    Some(address),
                    format!(
                        "stopped exploring function {:#010X} after {} basic blocks \
                         (max_blocks_per_root)",
                        seed.address, self.options.max_blocks_per_root
                    ),
                );
                break;
            }
            if self.block_at.contains_key(&address) {
                continue;
            }
            if let Some(offset) = self.rom.offset_of(address) {
                match self.classes[offset] {
                    CODE => {
                        if self.instruction_start.contains_key(&address) {
                            // The destination is an instruction some earlier block already
                            // decoded. Give the edge a block boundary to land on.
                            self.split_block_containing(address);
                        } else {
                            self.push_unresolved(
                                address,
                                Some(seed.address),
                                UnresolvedKind::InsideFunction,
                                format!(
                                    "control flow reaches {address:#010X}, which is inside \
                                     an already analysed instruction"
                                ),
                            );
                        }
                        continue;
                    }
                    DATA | COPIED => {
                        self.push_unresolved(
                            address,
                            Some(seed.address),
                            UnresolvedKind::InsideFunction,
                            format!(
                                "control flow reaches {address:#010X}, which is classified \
                                 as data"
                            ),
                        );
                        continue;
                    }
                    _ => {}
                }
            }
            if self.function_at.contains_key(&address) && address != seed.address {
                // A call or tail jump to another function: the edge already points there.
                continue;
            }
            if address % alignment(mode) != 0 {
                self.push_unresolved(
                    address,
                    Some(seed.address),
                    UnresolvedKind::RejectedSeed,
                    format!(
                        "block start {address:#010X} is not {}-byte aligned",
                        alignment(mode)
                    ),
                );
                continue;
            }
            let zeros = self.zero_run(address);
            if zeros >= 8 {
                self.mark_data(address, zeros.min(64 * 1024));
                self.push_unresolved(
                    address,
                    Some(seed.address),
                    UnresolvedKind::RejectedSeed,
                    format!("control flow reaches zero padding at {address:#010X}"),
                );
                continue;
            }

            let block = self.build_block(function_index, address, mode);
            let block_index = self.blocks.len();
            for successor in &block.successors {
                if matches!(
                    successor.kind,
                    EdgeKind::Branch | EdgeKind::Fallthrough | EdgeKind::JumpTable
                ) && seen.insert(successor.address)
                {
                    pending.push_back((successor.address, successor.mode));
                }
            }
            let instruction_count = block.instructions.len();
            self.blocks.push(block);
            self.block_at.insert(address, block_index);
            let function = &mut self.functions[function_index];
            function.blocks.push(block_index);
            function.instruction_count += instruction_count;
            built += 1;
        }

        let mut span_start = u32::MAX;
        let mut span_end = 0u32;
        for &block_index in &self.functions[function_index].blocks {
            let block = &self.blocks[block_index];
            span_start = span_start.min(block.address);
            if let Some(last) = block.instructions.last() {
                span_end = span_end.max(last.end());
            }
        }
        if span_start != u32::MAX {
            let function = &mut self.functions[function_index];
            function.span_start = span_start;
            function.span_end = span_end.max(span_start);
        }
    }

    /// Splits the block that owns the instruction at `address`, so a jump can land on a
    /// block boundary without duplicating instructions.
    ///
    /// A branch into the middle of a straight-line run is normal compiled code (loop heads,
    /// shared labels). The bytes stay decoded once; only the CFG is cut, which is what code
    /// generation needs.
    fn split_block_containing(&mut self, address: u32) -> bool {
        let Some(&block_index) = self.instruction_start.get(&address) else {
            return false;
        };
        if self.block_at.contains_key(&address) {
            return true;
        }
        let Some(position) = self.blocks[block_index]
            .instructions
            .iter()
            .position(|instruction| instruction.address == address)
        else {
            return false;
        };
        if position == 0 {
            self.block_at.insert(address, block_index);
            return true;
        }

        let block = &mut self.blocks[block_index];
        let mode = block.mode;
        let function = block.function;
        let tail = block.instructions.split_off(position);
        let old_terminator = block.terminator.clone();
        let old_successors = block.successors.clone();
        let tail_calls: Vec<CallSite> = block
            .calls
            .iter()
            .copied()
            .filter(|call| call.address >= address)
            .collect();
        block.calls.retain(|call| call.address < address);
        block.terminator = Terminator::Fallthrough;
        block.successors = vec![Successor {
            address,
            mode,
            kind: EdgeKind::Fallthrough,
        }];

        let new_index = self.blocks.len();
        for instruction in &tail {
            self.instruction_start
                .insert(instruction.address, new_index);
        }
        self.blocks.push(AnalyzedBlock {
            function,
            address,
            mode,
            instructions: tail,
            terminator: old_terminator,
            successors: old_successors,
            calls: tail_calls,
        });
        self.block_at.insert(address, new_index);
        self.functions[function].blocks.push(new_index);
        true
    }

    fn build_block(&mut self, function_index: usize, start: u32, mode: Mode) -> AnalyzedBlock {
        let function_address = self.functions[function_index].address;
        let mut address = start;
        let mut instructions: Vec<InstructionAt> = Vec::new();
        let mut successors: Vec<Successor> = Vec::new();
        let mut calls: Vec<CallSite> = Vec::new();
        let mut known: [Option<u32>; 16] = [None; 16];
        let mut code_events = 0usize;

        let terminator = loop {
            if instructions.len() >= MAX_INSTRUCTIONS_PER_BLOCK {
                // A straight-line run this long without a single branch or return is not
                // how compiled code looks; give the bytes back to the suspect bucket
                // instead of claiming 16 KiB of data as instructions.
                self.warn(
                    Some(start),
                    format!(
                        "block at {start:#010X} hit the {MAX_INSTRUCTIONS_PER_BLOCK}-instruction \
                         limit; its bytes are reported as suspect"
                    ),
                );
                for instruction in &instructions {
                    self.mark_suspect_force(instruction.address, usize::from(instruction.size));
                }
                break Terminator::Limit;
            }
            let Some(offset) = self.rom.offset_of(address) else {
                break Terminator::OutsideImage;
            };
            if address % alignment(mode) != 0 {
                break Terminator::OutsideImage;
            }
            if !instructions.is_empty() {
                let zeros = self.zero_run(address);
                if zeros >= 8 {
                    self.mark_data(address, zeros.min(64 * 1024));
                    break Terminator::DataBoundary;
                }
            }
            if !instructions.is_empty() {
                if self.block_at.contains_key(&address) || self.function_at.contains_key(&address) {
                    successors.push(Successor {
                        address,
                        mode,
                        kind: EdgeKind::Fallthrough,
                    });
                    break Terminator::Fallthrough;
                }
                if matches!(self.classes[offset], DATA | COPIED | SUSPECT) {
                    break Terminator::DataBoundary;
                }
                if self.classes[offset] == CODE {
                    if self.instruction_start.contains_key(&address) {
                        // The linear run reaches an instruction another block already
                        // decoded: the edge is real, it just needs a block boundary.
                        successors.push(Successor {
                            address,
                            mode,
                            kind: EdgeKind::Fallthrough,
                        });
                        break Terminator::Fallthrough;
                    }
                    self.push_unresolved(
                        address,
                        Some(function_address),
                        UnresolvedKind::InsideFunction,
                        format!("block runs into {address:#010X}, inside another instruction"),
                    );
                    break Terminator::Fallthrough;
                }
            }

            let Some((raw, length)) = self.read_instruction(address) else {
                break Terminator::OutsideImage;
            };
            let Ok(decoded) = decode(mode, &raw[..length], address) else {
                break Terminator::OutsideImage;
            };
            let instruction = decoded.instruction;
            let size = decoded.size;

            if instruction.condition == Condition::Nv || instruction.is_undefined() {
                self.mark_suspect(address, usize::from(size));
                self.push_unresolved(
                    address,
                    Some(function_address),
                    UnresolvedKind::UndefinedEncoding,
                    format!("{instruction} at {address:#010X} is not a legal ARMv4T encoding"),
                );
                break Terminator::Undefined {
                    raw: instruction.undefined_raw().unwrap_or_default(),
                };
            }

            if instructions.len() >= 64 && code_events == 0 {
                // Sixty-four instructions with no memory access, branch or call is a
                // number table being decoded as instructions, not a function body.
                for instruction in &instructions {
                    self.mark_suspect_force(instruction.address, usize::from(instruction.size));
                }
                self.warn(
                    Some(start),
                    format!(
                        "block at {start:#010X} decodes as {}+ operations with no memory \
                         access or branch; its bytes are reported as suspect",
                        instructions.len()
                    ),
                );
                break Terminator::DataBoundary;
            }

            self.claim_code(address, usize::from(size));
            if is_code_event(&instruction) {
                code_events += 1;
            }
            // Remember which block owns this instruction so a later edge can split the
            // block instead of reporting a false overlap.
            self.instruction_start.insert(address, self.blocks.len());
            let step = self.step(
                function_index,
                address,
                mode,
                size,
                &instruction,
                &mut known,
                &mut successors,
                &mut calls,
            );
            instructions.push(InstructionAt {
                address,
                size,
                instruction,
            });
            match step {
                Step::Continue => address = address.wrapping_add(u32::from(size)),
                Step::Terminate(terminator) => break terminator,
            }
        };

        AnalyzedBlock {
            function: function_index,
            address: start,
            mode,
            instructions,
            terminator,
            successors,
            calls,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        function_index: usize,
        address: u32,
        mode: Mode,
        size: u8,
        instruction: &Instruction,
        known: &mut [Option<u32>; 16],
        successors: &mut Vec<Successor>,
        calls: &mut Vec<CallSite>,
    ) -> Step {
        match instruction.op {
            Op::Branch { target, link } => {
                if link {
                    let return_address = address.wrapping_add(u32::from(size));
                    // Thumb `bl` marks the return address as Thumb in bit 0 of LR.
                    let link_value = if mode == Mode::Thumb {
                        return_address | 1
                    } else {
                        return_address
                    };
                    if instruction.condition.is_always() {
                        known[Reg::LR.index()] = Some(link_value);
                    } else {
                        known[Reg::LR.index()] = None;
                    }
                    let recorded = normalize_rom_address(target).unwrap_or(target);
                    calls.push(CallSite {
                        address,
                        target: recorded,
                    });
                    self.queue_call(function_index, address, target, mode);
                    Step::Continue
                } else if instruction.condition.is_always() {
                    self.push_branch(successors, target, mode, function_index, address);
                    Step::Terminate(Terminator::Branch { target })
                } else {
                    let fallthrough = address.wrapping_add(u32::from(size));
                    self.push_branch(successors, target, mode, function_index, address);
                    self.push_branch(successors, fallthrough, mode, function_index, address);
                    Step::Terminate(Terminator::ConditionalBranch {
                        target,
                        fallthrough,
                    })
                }
            }
            Op::BranchExchange { rm } => self.step_branch_exchange(
                function_index,
                address,
                mode,
                size,
                instruction,
                rm,
                known,
                successors,
            ),
            Op::DataProcessing(data) => self.step_data_processing(
                function_index,
                address,
                mode,
                size,
                instruction,
                data,
                known,
                successors,
            ),
            Op::SingleTransfer(transfer) => self.step_single_transfer(
                function_index,
                address,
                mode,
                size,
                instruction,
                transfer,
                known,
                successors,
            ),
            Op::HalfwordTransfer(transfer) => {
                self.step_halfword_transfer(address, mode, instruction, transfer, known)
            }
            Op::BlockTransfer(transfer) => self.step_block_transfer(
                function_index,
                address,
                mode,
                size,
                instruction,
                transfer,
                known,
                successors,
            ),
            Op::Multiply(multiply) => {
                let pc = pc_value(address, mode);
                let definite = instruction.condition.is_always();
                let value = read_known(known, multiply.rm, pc).and_then(|rm| {
                    read_known(known, multiply.rs, pc).and_then(|rs| {
                        let product = rm.wrapping_mul(rs);
                        match multiply.accumulate {
                            Some(accumulator) => read_known(known, accumulator, pc)
                                .map(|addend| product.wrapping_add(addend)),
                            None => Some(product),
                        }
                    })
                });
                set_known(known, multiply.rd, value, definite);
                Step::Continue
            }
            Op::MultiplyLong(multiply) => {
                set_known(known, multiply.rd_lo, None, false);
                set_known(known, multiply.rd_hi, None, false);
                Step::Continue
            }
            Op::Swap { rd, .. } => {
                set_known(known, rd, None, false);
                Step::Continue
            }
            Op::Extend { kind, rd, rm } => {
                let pc = pc_value(address, mode);
                let definite = instruction.condition.is_always();
                let value = read_known(known, rm, pc).map(|value| match kind {
                    armerald_arm::ExtensionKind::ZeroByte => value & 0xFF,
                    armerald_arm::ExtensionKind::ZeroHalfword => value & 0xFFFF,
                    armerald_arm::ExtensionKind::SignByte => {
                        ((value & 0xFF) as u8 as i8 as i32) as u32
                    }
                    armerald_arm::ExtensionKind::SignHalfword => {
                        ((value & 0xFFFF) as u16 as i16 as i32) as u32
                    }
                });
                set_known(known, rd, value, definite);
                Step::Continue
            }
            Op::Mrs { rd, .. } => {
                set_known(known, rd, None, false);
                Step::Continue
            }
            Op::Msr { .. } => Step::Continue,
            Op::Coprocessor(coprocessor) => {
                if let armerald_arm::CoprocessorOp::Register { load: true, rd, .. } = coprocessor {
                    set_known(known, rd, None, false);
                }
                Step::Continue
            }
            Op::SoftwareInterrupt { comment } => {
                if instruction.condition.is_always() {
                    self.detect_copy(address, comment, known);
                }
                // The BIOS is free to clobber the argument/scratch registers.
                for register in [Reg::R0, Reg::R1, Reg::R2, Reg::R3, Reg::R12] {
                    known[register.index()] = None;
                }
                Step::Continue
            }
            Op::Undefined { .. } => Step::Terminate(Terminator::Undefined { raw: 0 }),
            // `Op` is `#[non_exhaustive]`: an operation the decoder gains later must not
            // silently become a control-flow edge.
            _ => Step::Continue,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_branch_exchange(
        &mut self,
        function_index: usize,
        address: u32,
        mode: Mode,
        size: u8,
        instruction: &Instruction,
        rm: Reg,
        known: &mut [Option<u32>; 16],
        successors: &mut Vec<Successor>,
    ) -> Step {
        if rm == Reg::LR {
            return self.return_terminator(instruction, address, size, mode, successors);
        }
        let function_address = self.functions[function_index].address;
        let Some(target) = known[rm.index()] else {
            self.push_unresolved(
                address,
                Some(function_address),
                UnresolvedKind::IndirectBranch,
                instruction.to_string(),
            );
            self.push_fallthrough(instruction, address, size, mode, successors);
            return Step::Terminate(Terminator::Indirect { register: rm });
        };
        let step = self.resolved_jump(address, target, mode, true, function_index, successors);
        self.push_fallthrough(instruction, address, size, mode, successors);
        step
    }

    #[allow(clippy::too_many_arguments)]
    fn step_data_processing(
        &mut self,
        function_index: usize,
        address: u32,
        mode: Mode,
        size: u8,
        instruction: &Instruction,
        data: DataProcessing,
        known: &mut [Option<u32>; 16],
        successors: &mut Vec<Successor>,
    ) -> Step {
        let function_address = self.functions[function_index].address;
        let definite = instruction.condition.is_always();
        let pc = pc_value(address, mode);

        if data.rd != Reg::PC {
            if data.op.writes_rd() {
                let value = alu_result(&data, pc, known);
                set_known(known, data.rd, value, definite);
            }
            return Step::Continue;
        }

        // Exception return: `movs pc, lr` / `subs pc, lr, #4`.
        if data.set_flags {
            if matches!(
                data.operand2,
                Operand2::Register {
                    rm: Reg::LR,
                    shift: None
                }
            ) {
                return self.return_terminator(instruction, address, size, mode, successors);
            }
            if data.op == AluOp::Sub
                && data.rn == Reg::LR
                && matches!(data.operand2, Operand2::Immediate(4))
            {
                return self.return_terminator(instruction, address, size, mode, successors);
            }
        }

        // `mov pc, lr` is the ordinary function return.
        if data.op == AluOp::Mov
            && matches!(
                data.operand2,
                Operand2::Register {
                    rm: Reg::LR,
                    shift: None
                }
            )
        {
            return self.return_terminator(instruction, address, size, mode, successors);
        }

        // `add pc, pc, rN, lsl #2`: a table of branch instructions rooted at pc + 8.
        if self.options.resolve_jump_tables
            && mode == Mode::Arm
            && data.op == AluOp::Add
            && data.rn == Reg::PC
        {
            if let Operand2::Register {
                shift: Some(shift), ..
            } = data.operand2
            {
                if shift.kind == ShiftKind::Lsl && shift.amount == ShiftAmount::Immediate(2) {
                    if let Some(step) =
                        self.arm_branch_table(address, instruction, function_address, successors)
                    {
                        return step;
                    }
                }
            }
        }

        // `add pc, pc, #imm` / `sub pc, pc, #imm`: a PC-relative jump inside the function.
        if data.rn == Reg::PC {
            if let Operand2::Immediate(immediate) = data.operand2 {
                let target = match data.op {
                    AluOp::Add => Some(pc.wrapping_add(immediate)),
                    AluOp::Sub => Some(pc.wrapping_sub(immediate)),
                    _ => None,
                };
                if let Some(target) = target {
                    self.push_branch(successors, target, mode, function_index, address);
                    return Step::Terminate(Terminator::Branch { target });
                }
            }
        }

        if let Some(value) = alu_result(&data, pc, known) {
            let step = self.resolved_jump(address, value, mode, false, function_index, successors);
            self.push_fallthrough(instruction, address, size, mode, successors);
            return step;
        }

        self.push_unresolved(
            address,
            Some(function_address),
            UnresolvedKind::IndirectBranch,
            instruction.to_string(),
        );
        self.push_fallthrough(instruction, address, size, mode, successors);
        Step::Terminate(Terminator::Indirect { register: data.rn })
    }

    #[allow(clippy::too_many_arguments)]
    fn step_single_transfer(
        &mut self,
        function_index: usize,
        address: u32,
        mode: Mode,
        size: u8,
        instruction: &Instruction,
        transfer: SingleTransfer,
        known: &mut [Option<u32>; 16],
        successors: &mut Vec<Successor>,
    ) -> Step {
        let function_address = self.functions[function_index].address;
        let definite = instruction.condition.is_always();

        if transfer.load && transfer.rd == Reg::PC {
            if self.options.resolve_jump_tables && mode == Mode::Arm && is_pointer_table(&transfer)
            {
                if let Some(step) =
                    self.arm_pointer_table(address, instruction, function_address, successors)
                {
                    return step;
                }
            }
            match self.jump_target_from_transfer(address, mode, &transfer, known) {
                Some(value) => {
                    let step =
                        self.resolved_jump(address, value, mode, false, function_index, successors);
                    self.push_fallthrough(instruction, address, size, mode, successors);
                    step
                }
                None => {
                    self.push_unresolved(
                        address,
                        Some(function_address),
                        UnresolvedKind::IndirectBranch,
                        instruction.to_string(),
                    );
                    self.push_fallthrough(instruction, address, size, mode, successors);
                    Step::Terminate(Terminator::Indirect {
                        register: transfer.rn,
                    })
                }
            }
        } else if transfer.load {
            let value = self.load_transfer_value(address, mode, &transfer, known);
            set_known(known, transfer.rd, value, definite);
            if matches!(
                transfer.addressing,
                Addressing::PreIndexed | Addressing::PostIndexed
            ) {
                known[transfer.rn.index()] = None;
            }
            Step::Continue
        } else {
            if definite {
                self.detect_pointer_store(address, mode, &transfer, known);
            }
            if matches!(
                transfer.addressing,
                Addressing::PreIndexed | Addressing::PostIndexed
            ) {
                known[transfer.rn.index()] = None;
            }
            Step::Continue
        }
    }

    fn step_halfword_transfer(
        &mut self,
        address: u32,
        mode: Mode,
        instruction: &Instruction,
        transfer: HalfwordTransfer,
        known: &mut [Option<u32>; 16],
    ) -> Step {
        if transfer.load && transfer.rd == Reg::PC {
            // LDRH does not accept PC as destination on ARMv4T; treat it as an unresolved
            // indirect jump rather than pretending it returns.
            self.push_unresolved(
                address,
                None,
                UnresolvedKind::IndirectBranch,
                instruction.to_string(),
            );
            return Step::Terminate(Terminator::Indirect {
                register: transfer.rn,
            });
        }
        if transfer.load {
            let value = self.load_halfword_value(address, mode, &transfer, known);
            set_known(known, transfer.rd, value, instruction.condition.is_always());
        }
        if matches!(
            transfer.addressing,
            Addressing::PreIndexed | Addressing::PostIndexed
        ) {
            known[transfer.rn.index()] = None;
        }
        Step::Continue
    }

    #[allow(clippy::too_many_arguments)]
    fn step_block_transfer(
        &mut self,
        function_index: usize,
        address: u32,
        mode: Mode,
        size: u8,
        instruction: &Instruction,
        transfer: BlockTransfer,
        known: &mut [Option<u32>; 16],
        successors: &mut Vec<Successor>,
    ) -> Step {
        let function_address = self.functions[function_index].address;
        if transfer.load {
            for register in 0..15u32 {
                if transfer.registers & (1 << register) != 0 {
                    known[register as usize] = None;
                }
            }
            if transfer.registers & (1 << 15) != 0 {
                if transfer.psr_or_user || transfer.base == Reg::SP {
                    return self.return_terminator(instruction, address, size, mode, successors);
                }
                self.push_unresolved(
                    address,
                    Some(function_address),
                    UnresolvedKind::IndirectBranch,
                    instruction.to_string(),
                );
                return Step::Terminate(Terminator::Indirect {
                    register: transfer.base,
                });
            }
        } else if transfer.write_back {
            known[transfer.base.index()] = None;
        }
        Step::Continue
    }

    /// Queues a direct call target and records why it was not followed when that fails.
    fn queue_call(&mut self, function_index: usize, site: u32, target: u32, mode: Mode) {
        let function_address = self.functions[function_index].address;
        let Some(normalized) = normalize_rom_address(target) else {
            self.push_unresolved(
                site,
                Some(function_address),
                UnresolvedKind::OutsideImage,
                format!("call to {target:#010X} leaves the cartridge"),
            );
            return;
        };
        if normalized % alignment(mode) != 0 {
            self.push_unresolved(
                site,
                Some(function_address),
                UnresolvedKind::RejectedSeed,
                format!(
                    "call target {normalized:#010X} is not {}-byte aligned for {} code",
                    alignment(mode),
                    mode
                ),
            );
            return;
        }
        self.seed(normalized, mode, DiscoverySource::Call);
    }

    /// Pushes a direct branch edge, reporting it when it cannot be followed.
    fn push_branch(
        &mut self,
        successors: &mut Vec<Successor>,
        target: u32,
        mode: Mode,
        function_index: usize,
        site: u32,
    ) {
        let function_address = self.functions[function_index].address;
        match normalize_rom_address(target) {
            Some(normalized) if normalized % alignment(mode) == 0 => {
                successors.push(Successor {
                    address: normalized,
                    mode,
                    kind: EdgeKind::Branch,
                });
            }
            Some(normalized) => self.push_unresolved(
                site,
                Some(function_address),
                UnresolvedKind::RejectedSeed,
                format!(
                    "branch target {normalized:#010X} is not {}-byte aligned",
                    alignment(mode)
                ),
            ),
            None => self.push_unresolved(
                site,
                Some(function_address),
                UnresolvedKind::OutsideImage,
                format!("branch to {target:#010X} leaves the cartridge"),
            ),
        }
    }

    /// Adds the fall-through edge of a conditional jump so both paths stay live.
    fn push_fallthrough(
        &mut self,
        instruction: &Instruction,
        address: u32,
        size: u8,
        mode: Mode,
        successors: &mut Vec<Successor>,
    ) {
        if !instruction.condition.is_always() {
            successors.push(Successor {
                address: address.wrapping_add(u32::from(size)),
                mode,
                kind: EdgeKind::Fallthrough,
            });
        }
    }

    /// Builds the terminator of a return instruction, keeping the fall-through edge when
    /// the return is conditional (`bxne lr`, `popne {pc}`, `movne pc, lr`).
    fn return_terminator(
        &mut self,
        instruction: &Instruction,
        address: u32,
        size: u8,
        mode: Mode,
        successors: &mut Vec<Successor>,
    ) -> Step {
        if instruction.condition.is_always() {
            return Step::Terminate(Terminator::Return);
        }
        let fallthrough = address.wrapping_add(u32::from(size));
        self.push_fallthrough(instruction, address, size, mode, successors);
        Step::Terminate(Terminator::ConditionalReturn { fallthrough })
    }

    /// Resolves a jump through a register to a constant address.
    fn resolved_jump(
        &mut self,
        from: u32,
        raw: u32,
        current_mode: Mode,
        via_bx: bool,
        function_index: usize,
        successors: &mut Vec<Successor>,
    ) -> Step {
        let function_address = self.functions[function_index].address;
        let target = raw & !1;
        let target_mode = if via_bx {
            if raw & 1 != 0 { Mode::Thumb } else { Mode::Arm }
        } else {
            if raw & 1 != 0 {
                self.warn(
                    Some(from),
                    format!(
                        "jump target {raw:#010X} has bit 0 set but {} cannot switch \
                         instruction set; interpreting it as {target:#010X} in {current_mode}",
                        "this instruction"
                    ),
                );
            }
            current_mode
        };

        let Some(normalized) = normalize_rom_address(target) else {
            self.push_unresolved(
                from,
                Some(function_address),
                UnresolvedKind::OutsideImage,
                format!("indirect jump to {raw:#010X} leaves the cartridge"),
            );
            return Step::Terminate(Terminator::TailCall { target });
        };
        if normalized % alignment(target_mode) != 0 {
            self.push_unresolved(
                from,
                Some(function_address),
                UnresolvedKind::RejectedSeed,
                format!(
                    "indirect jump target {normalized:#010X} is not {}-byte aligned",
                    alignment(target_mode)
                ),
            );
            return Step::Terminate(Terminator::TailCall { target: normalized });
        }

        if self.block_at.contains_key(&normalized) || self.function_at.contains_key(&normalized) {
            successors.push(Successor {
                address: normalized,
                mode: target_mode,
                kind: EdgeKind::Branch,
            });
            return Step::Terminate(Terminator::Branch { target: normalized });
        }
        if let Some(offset) = self.rom.offset_of(normalized) {
            if self.classes[offset] == CODE {
                self.push_unresolved(
                    from,
                    Some(function_address),
                    UnresolvedKind::InsideFunction,
                    format!(
                        "indirect jump to {normalized:#010X} lands inside an analysed \
                         instruction"
                    ),
                );
                return Step::Terminate(Terminator::Indirect { register: Reg::PC });
            }
        }

        successors.push(Successor {
            address: normalized,
            mode: target_mode,
            kind: EdgeKind::TailCall,
        });
        self.seed(normalized, target_mode, DiscoverySource::IndirectJump);
        Step::Terminate(Terminator::TailCall { target: normalized })
    }

    /// Computes the value a `ldr pc, …` instruction jumps to, if it is static.
    fn jump_target_from_transfer(
        &mut self,
        address: u32,
        mode: Mode,
        transfer: &SingleTransfer,
        known: &[Option<u32>; 16],
    ) -> Option<u32> {
        let pc = pc_value(address, mode);
        if transfer.byte {
            return None;
        }
        match transfer.rn {
            Reg::PC => {
                if transfer.addressing != Addressing::Offset || !transfer.add {
                    return None;
                }
                match transfer.offset {
                    Operand2::Immediate(offset) => {
                        let pool = pc.wrapping_add(offset);
                        self.record_pool(pool, 4);
                        read_word(self.rom, pool)
                    }
                    Operand2::Register { .. } => None,
                }
            }
            _ => {
                let base = read_known(known, transfer.rn, pc)?;
                let offset = match transfer.offset {
                    Operand2::Immediate(offset) => offset,
                    Operand2::Register { .. } => return None,
                };
                let effective = match transfer.addressing {
                    Addressing::Offset | Addressing::PreIndexed => {
                        if transfer.add {
                            base.wrapping_add(offset)
                        } else {
                            base.wrapping_sub(offset)
                        }
                    }
                    Addressing::PostIndexed => base,
                };
                read_word(self.rom, effective)
            }
        }
    }

    /// Loads a value into a register when the source is a cartridge constant.
    ///
    /// Also records literal pools and cartridge locations read as data, which is how data
    /// ranges are discovered without disassembling them.
    fn load_transfer_value(
        &mut self,
        address: u32,
        mode: Mode,
        transfer: &SingleTransfer,
        known: &[Option<u32>; 16],
    ) -> Option<u32> {
        let pc = pc_value(address, mode);
        if transfer.rn == Reg::PC {
            if transfer.addressing != Addressing::Offset || !transfer.add {
                return None;
            }
            let Operand2::Immediate(offset) = transfer.offset else {
                return None;
            };
            let width = if transfer.byte { 1 } else { 4 };
            let pool = pc.wrapping_add(offset);
            self.record_pool(pool, width);
            let value = if transfer.byte {
                u32::from(read_byte(self.rom, pool)?)
            } else {
                read_word(self.rom, pool)?
            };
            let is_table = if self.options.scan_pointer_tables {
                self.scan_table_at(value)
            } else {
                false
            };
            if !is_table && self.options.scan_pointer_tables {
                self.scan_data_window(value);
            }
            if self.options.follow_literal_function_pointers && !is_table {
                self.seed_code_pointer(value, DiscoverySource::LiteralPointer);
            }
            Some(value)
        } else {
            let base = read_known(known, transfer.rn, pc)?;
            if self.options.scan_pointer_tables {
                self.scan_table_at(base);
            }
            let offset = match transfer.offset {
                Operand2::Immediate(offset) => offset,
                Operand2::Register { .. } => return None,
            };
            let effective = match transfer.addressing {
                Addressing::Offset | Addressing::PreIndexed => {
                    if transfer.add {
                        base.wrapping_add(offset)
                    } else {
                        base.wrapping_sub(offset)
                    }
                }
                Addressing::PostIndexed => base,
            };
            // Reading RAM or I/O: state that only exists at runtime.
            normalize_rom_address(effective)?;
            let width = if transfer.byte { 1 } else { 4 };
            self.mark_data(effective, width);
            if transfer.byte {
                Some(u32::from(read_byte(self.rom, effective)?))
            } else {
                read_word(self.rom, effective)
            }
        }
    }

    fn load_halfword_value(
        &mut self,
        address: u32,
        mode: Mode,
        transfer: &HalfwordTransfer,
        known: &[Option<u32>; 16],
    ) -> Option<u32> {
        let pc = pc_value(address, mode);
        let base = read_known(known, transfer.rn, pc)?;
        let offset = match transfer.offset {
            HalfwordOffset::Immediate(offset) => u32::from(offset),
            HalfwordOffset::Register(_) => return None,
        };
        let effective = match transfer.addressing {
            Addressing::Offset | Addressing::PreIndexed => {
                if transfer.add {
                    base.wrapping_add(offset)
                } else {
                    base.wrapping_sub(offset)
                }
            }
            Addressing::PostIndexed => base,
        };
        normalize_rom_address(effective)?;
        match transfer.kind {
            HalfwordKind::UnsignedHalfword => {
                self.mark_data(effective, 2);
                Some(u32::from(read_halfword(self.rom, effective)?))
            }
            HalfwordKind::SignedHalfword => {
                self.mark_data(effective, 2);
                let value = read_halfword(self.rom, effective)?;
                Some(((value as i16) as i32) as u32)
            }
            HalfwordKind::SignedByte => {
                self.mark_data(effective, 1);
                let value = read_byte(self.rom, effective)?;
                Some(((value as i8) as i32) as u32)
            }
        }
    }

    /// Detects a store whose value is a cartridge code pointer.
    ///
    /// Two cases are interesting. A write to `0x03007FFC` installs the BIOS IRQ handler;
    /// any other store of a known cartridge code pointer installs a callback or a task
    /// function that the game will jump through later. Both make the target a function
    /// entry. The second rule deliberately does not require the effective address: task
    /// tables are indexed by a register, so `str r1, [r0, r2]` is the common shape.
    fn detect_pointer_store(
        &mut self,
        address: u32,
        mode: Mode,
        transfer: &SingleTransfer,
        known: &[Option<u32>; 16],
    ) {
        if transfer.load || transfer.rd == Reg::PC {
            return;
        }
        let Some(value) = known[transfer.rd.index()] else {
            return;
        };
        let pc = pc_value(address, mode);
        if let (Some(base), Operand2::Immediate(offset)) =
            (read_known(known, transfer.rn, pc), transfer.offset)
        {
            let effective = match transfer.addressing {
                Addressing::Offset | Addressing::PreIndexed => {
                    if transfer.add {
                        base.wrapping_add(offset)
                    } else {
                        base.wrapping_sub(offset)
                    }
                }
                Addressing::PostIndexed => base,
            };
            if effective == IRQ_HANDLER_POINTER {
                self.seed_code_pointer(value, DiscoverySource::InterruptHandler);
                return;
            }
        }
        let Some(target) = normalize_rom_address(value & !1) else {
            return;
        };
        let target_mode = if value & 1 != 0 {
            Mode::Thumb
        } else {
            Mode::Arm
        };
        if target % alignment(target_mode) == 0 && self.plausible_entry(target, target_mode) {
            self.seed(target, target_mode, DiscoverySource::PointerStore);
        }
    }

    /// Queues a code pointer that came from the cartridge, following the ARM interworking
    /// convention (bit 0 selects Thumb).
    fn seed_code_pointer(&mut self, value: u32, source: DiscoverySource) {
        let address = value & !1;
        let mode = if value & 1 != 0 {
            Mode::Thumb
        } else {
            Mode::Arm
        };
        let Some(normalized) = normalize_rom_address(address) else {
            return;
        };
        if normalized % alignment(mode) == 0 {
            self.seed(normalized, mode, source);
        }
    }

    /// Detects `CpuSet`/`CpuFastSet` calls with constant arguments.
    fn detect_copy(&mut self, site: u32, comment: u32, known: &[Option<u32>; 16]) {
        if comment > 0xFF {
            return;
        }
        let (Some(source), Some(destination), Some(control)) = (
            known[Reg::R0.index()],
            known[Reg::R1.index()],
            known[Reg::R2.index()],
        ) else {
            return;
        };
        let count = (control & 0x001F_FFFF) as usize;
        if count == 0 {
            return;
        }
        let fill = control & 0x0100_0000 != 0;
        if fill {
            return;
        }
        // CpuSet (0x0B) copies halfwords or words; CpuFastSet (0x0C) always words.
        let word_copy = comment == 0x0C || control & 0x0400_0000 != 0;
        let Some(length) = count.checked_mul(if word_copy { 4 } else { 2 }) else {
            return;
        };
        if length > 4 * 1024 * 1024 {
            return;
        }
        let Some(normalized) = normalize_rom_address(source) else {
            return;
        };
        self.register_copy(normalized, destination, length, site);
    }

    /// Records a copy whose source, destination and length are all constants.
    fn register_copy(&mut self, source: u32, destination: u32, length: usize, site: u32) {
        let Some(normalized) = normalize_rom_address(source) else {
            return;
        };
        if self.rom.offset_of(normalized).is_none() || !in_writable_ram(destination) {
            return;
        }
        let key = (normalized, destination, site);
        self.copies.entry(key).or_insert(CopiedRegion {
            source: normalized,
            destination,
            length,
            site,
        });
        self.classify_copied(normalized, length, destination);
    }

    /// Marks a copied blob as `copied-code` when the evidence supports it.
    ///
    /// The destination must be IWRAM (where the cartridge's hot code is copied) and the
    /// source must decode as a plausible function in one of the two instruction sets.
    /// When the range was already classified, the earlier, stronger evidence wins.
    fn classify_copied(&mut self, source: u32, length: usize, destination: u32) {
        if !(IWRAM_START..=IWRAM_END).contains(&destination) {
            return;
        }
        let Some(offset) = self.rom.offset_of(source) else {
            return;
        };
        let Some(end) = offset
            .checked_add(length)
            .map(|end| end.min(self.classes.len()))
        else {
            return;
        };
        if end <= offset {
            return;
        }
        if self.classes[offset..end]
            .iter()
            .any(|&class| class != UNKNOWN)
        {
            if self.classes[offset..end].contains(&CODE) {
                self.warn(
                    Some(source),
                    format!(
                        "copy source {source:#010X} overlaps already analysed code; keeping the \
                         code classification"
                    ),
                );
            }
            return;
        }
        let plausible = looks_like_code(self.rom, source, Mode::Arm)
            || looks_like_code(self.rom, source, Mode::Thumb);
        if plausible {
            for class in &mut self.classes[offset..end] {
                *class = COPIED;
            }
        }
    }

    fn claim_code(&mut self, address: u32, size: usize) {
        let Some(offset) = self.rom.offset_of(address) else {
            return;
        };
        let end = (offset + size).min(self.classes.len());
        for index in offset..end {
            match self.classes[index] {
                DATA | COPIED => {
                    let owner = self
                        .owner_of(address)
                        .map(|owner| format!(" ({owner})"))
                        .unwrap_or_default();
                    self.warn(
                        Some(address),
                        format!(
                            "instruction at {address:#010X} overlaps a byte classified as \
                             data{owner}"
                        ),
                    );
                }
                _ => self.classes[index] = CODE,
            }
        }
    }

    fn mark_data(&mut self, address: u32, size: usize) {
        let Some(offset) = self.rom.offset_of(address) else {
            return;
        };
        let end = (offset + size).min(self.classes.len());
        for index in offset..end {
            match self.classes[index] {
                UNKNOWN | SUSPECT => self.classes[index] = DATA,
                CODE => {
                    let owner = self
                        .owner_of(address)
                        .map(|owner| format!(" ({owner})"))
                        .unwrap_or_default();
                    self.warn(
                        Some(address),
                        format!(
                            "literal pool at {address:#010X} overlaps already analysed \
                             code{owner}"
                        ),
                    );
                }
                _ => {}
            }
        }
    }

    /// Describes the function and block that decoded `address`, for diagnostics.
    fn owner_of(&self, address: u32) -> Option<String> {
        for delta in 0..4u32 {
            let candidate = address.wrapping_sub(delta);
            if let Some(&block_index) = self.instruction_start.get(&candidate) {
                let block = self.blocks.get(block_index)?;
                let function = self.functions.get(block.function)?;
                return Some(format!(
                    "decoded as {} code in function {:#010X}, block {:#010X}",
                    block.mode.as_str(),
                    function.address,
                    block.address
                ));
            }
        }
        None
    }

    fn mark_suspect(&mut self, address: u32, size: usize) {
        let Some(offset) = self.rom.offset_of(address) else {
            return;
        };
        let end = (offset + size).min(self.classes.len());
        for class in &mut self.classes[offset..end] {
            if *class == UNKNOWN {
                *class = SUSPECT;
            }
        }
    }

    /// Demotes already-claimed code to suspect (used when a block hits the instruction cap).
    fn mark_suspect_force(&mut self, address: u32, size: usize) {
        let Some(offset) = self.rom.offset_of(address) else {
            return;
        };
        let end = (offset + size).min(self.classes.len());
        for class in &mut self.classes[offset..end] {
            if !matches!(*class, DATA | COPIED) {
                *class = SUSPECT;
            }
        }
    }

    /// Number of consecutive zero bytes at `address`, capped so a sparse image stays cheap.
    fn zero_run(&self, address: u32) -> usize {
        let Some(offset) = self.rom.offset_of(address) else {
            return 0;
        };
        let bytes = &self.rom.bytes()[offset..];
        let capped = &bytes[..bytes.len().min(64 * 1024)];
        capped.iter().take_while(|&&byte| byte == 0).count()
    }

    /// Remembers a PC-relative literal as data (a pool word is never an instruction).
    fn record_pool(&mut self, address: u32, size: usize) {
        if normalize_rom_address(address).is_none() {
            return;
        }
        self.mark_data(address, size);
    }

    fn push_unresolved(
        &mut self,
        address: u32,
        function_address: Option<u32>,
        kind: UnresolvedKind,
        detail: String,
    ) {
        self.unresolved
            .entry((address, kind))
            .or_insert(Unresolved {
                address,
                function_address,
                kind,
                detail,
            });
    }

    fn warn(&mut self, address: Option<u32>, message: String) {
        self.warnings.insert((address.unwrap_or(u32::MAX), message));
    }

    /// Resolves an ARM table of branch instructions (`add pc, pc, rN, lsl #2`).
    fn arm_branch_table(
        &mut self,
        address: u32,
        instruction: &Instruction,
        function_address: u32,
        successors: &mut Vec<Successor>,
    ) -> Option<Step> {
        let base = address.wrapping_add(8);
        let mut targets = Vec::new();
        let mut entries = 0u32;
        while entries < MAX_JUMP_TABLE_ENTRIES {
            let entry_address = base.wrapping_add(entries * 4);
            let Some(word) = read_word(self.rom, entry_address) else {
                break;
            };
            let bytes = word.to_le_bytes();
            let Ok(decoded) = decode(Mode::Arm, &bytes, entry_address) else {
                break;
            };
            let Op::Branch {
                target,
                link: false,
            } = decoded.instruction.op
            else {
                break;
            };
            if !decoded.instruction.condition.is_always() {
                break;
            }
            let Some(normalized) = normalize_rom_address(target) else {
                break;
            };
            if normalized % 4 != 0 {
                break;
            }
            targets.push(normalized);
            entries += 1;
        }
        if entries == 0 {
            return None;
        }

        self.mark_data(base, entries as usize * 4);
        for target in &targets {
            successors.push(Successor {
                address: *target,
                mode: Mode::Arm,
                kind: EdgeKind::JumpTable,
            });
        }
        if !instruction.condition.is_always() {
            successors.push(Successor {
                address: address.wrapping_add(4),
                mode: Mode::Arm,
                kind: EdgeKind::Fallthrough,
            });
        }
        let _ = function_address;
        Some(Step::Terminate(Terminator::JumpTable { entries }))
    }

    /// Resolves an ARM table of absolute pointers (`ldr pc, [pc, rN, lsl #2]`).
    fn arm_pointer_table(
        &mut self,
        address: u32,
        instruction: &Instruction,
        function_address: u32,
        successors: &mut Vec<Successor>,
    ) -> Option<Step> {
        let base = pc_value(address, Mode::Arm) & !3;
        let mut targets = Vec::new();
        let mut entries = 0u32;
        while entries < MAX_JUMP_TABLE_ENTRIES {
            let entry_address = base.wrapping_add(entries * 4);
            let Some(word) = read_word(self.rom, entry_address) else {
                break;
            };
            // `ldr pc` does not switch instruction set, so a Thumb pointer is not usable.
            if word & 1 != 0 {
                break;
            }
            let Some(normalized) = normalize_rom_address(word) else {
                break;
            };
            if normalized % 4 != 0 {
                break;
            }
            targets.push(normalized);
            entries += 1;
        }
        if entries == 0 {
            return None;
        }

        self.mark_data(base, entries as usize * 4);
        for target in &targets {
            successors.push(Successor {
                address: *target,
                mode: Mode::Arm,
                kind: EdgeKind::JumpTable,
            });
        }
        if !instruction.condition.is_always() {
            successors.push(Successor {
                address: address.wrapping_add(4),
                mode: Mode::Arm,
                kind: EdgeKind::Fallthrough,
            });
        }
        let _ = function_address;
        Some(Step::Terminate(Terminator::JumpTable { entries }))
    }

    /// Expands a function-pointer table the code has just referenced.
    ///
    /// The evidence here is strong: the program loaded `address` as a constant, so it is a
    /// table it uses. A run of adjacent words that decode as cartridge code pointers is
    /// accepted as a dispatcher, its words are classified as data, and each target is
    /// queued as a function. A run of one word is not a table (that is a plain function
    /// pointer, which the jump and store paths already handle), and a word that points at
    /// data ends the table instead of guessing past it.
    ///
    /// Returns `true` when `address` turned out to be a table, so the caller does not also
    /// treat the table base as a function pointer.
    fn scan_table_at(&mut self, address: u32) -> bool {
        let Some(base) = normalize_rom_address(address) else {
            return false;
        };
        if base % 4 != 0 || !self.scanned_tables.insert(base) {
            return false;
        }
        if self.function_at.contains_key(&base)
            || self.block_at.contains_key(&base)
            || self.instruction_start.contains_key(&base)
        {
            return false;
        }

        // Collect the whole candidate run first: the instruction set is a property of the
        // table, not of one word. An even target is not necessarily ARM, because a Thumb
        // `mov pc, rN` table stores even Thumb addresses (only `bx`/`blx` interwork).
        let mut targets: Vec<u32> = Vec::new();
        for entry in 0..MAX_POINTER_TABLE_ENTRIES {
            let entry_address = base.wrapping_add(entry * 4);
            let Some(word) = read_word(self.rom, entry_address) else {
                break;
            };
            // Do not use `code_pointer` here: it rejects even words that are not 4-byte
            // aligned, but a Thumb `mov pc` table stores such even Thumb targets.
            let Some(target) = normalize_rom_address(word & !1) else {
                break;
            };
            let Some(offset) = self.rom.offset_of(target) else {
                break;
            };
            if matches!(self.classes[offset], DATA | COPIED | SUSPECT) {
                break;
            }
            targets.push(target);
        }
        if targets.len() < 2 {
            return false;
        }

        let Some(mode) = self.table_mode(&targets) else {
            return false;
        };
        self.mark_data(base, targets.len() * 4);
        let mut queued = HashSet::new();
        for target in targets {
            if !self.function_at.contains_key(&target) && queued.insert(target) {
                self.seed_evidence(target, mode, DiscoverySource::PointerTable, true);
            }
        }
        true
    }

    /// Picks the instruction set a pointer table uses.
    ///
    /// Odd words are Thumb pointers and settle it; even words may belong to either state,
    /// so try ARM first (the common case) and fall back to Thumb when the whole run only
    /// validates as Thumb. Every entry must agree, which rejects tables that mix modes.
    fn table_mode(&self, entries: &[u32]) -> Option<Mode> {
        for mode in [Mode::Arm, Mode::Thumb] {
            let mut all = true;
            for &target in entries {
                let Some(offset) = self.rom.offset_of(target) else {
                    all = false;
                    break;
                };
                if !matches!(self.classes[offset], CODE) && !self.plausible_entry(target, mode) {
                    all = false;
                    break;
                }
                if self.classes[offset] == CODE {
                    if let Some(&index) = self.function_at.get(&target) {
                        if self.functions[index].mode != mode {
                            all = false;
                            break;
                        }
                    }
                }
            }
            if all {
                return Some(mode);
            }
        }
        None
    }

    /// Scans a data structure the code references for embedded Thumb code pointers.
    ///
    /// An odd word in cartridge data is a Thumb code pointer by the interworking ABI: data
    /// addresses are aligned, so data pointers are even. That makes this much stronger
    /// evidence than a bare ROM address, and it is how callbacks stored inside field tables
    /// are found. The candidate still has to pass [`Self::plausible_entry`] before it
    /// becomes a function.
    fn scan_data_window(&mut self, address: u32) {
        // A code pointer (odd Thumb address) is not a data window, and a data window is
        // scanned in whole 32-bit pointers. Both guards matter: marking an odd byte as data
        // used to poison the instruction that contained it.
        if address & 1 != 0 {
            return;
        }
        let Some(base) = normalize_rom_address(address) else {
            return;
        };
        if base % 4 != 0 || !self.scanned_windows.insert(base) {
            return;
        }
        if self.function_at.contains_key(&base) {
            return;
        }
        if let Some(offset) = self.rom.offset_of(base) {
            if self.classes[offset] == CODE {
                return;
            }
        }
        for index in 0..64u32 {
            let word_address = base.wrapping_add(index * 4);
            let Some(word) = read_word(self.rom, word_address) else {
                break;
            };
            if word & 1 == 0 {
                continue;
            }
            let Some((target, mode)) = code_pointer(word) else {
                continue;
            };
            if target >= base && target < base.wrapping_add(64 * 4) {
                continue;
            }
            let Some(offset) = self.rom.offset_of(target) else {
                continue;
            };
            if self.classes[offset] != UNKNOWN {
                continue;
            }
            if !self.plausible_entry(target, mode) {
                continue;
            }
            self.mark_data(word_address, 4);
            self.seed(target, mode, DiscoverySource::PointerTable);
        }
    }

    fn finish(mut self) -> Analysis {
        for function_index in 0..self.functions.len() {
            let mut calls = BTreeSet::new();
            for &block_index in &self.functions[function_index].blocks {
                for call in &self.blocks[block_index].calls {
                    calls.insert(call.target);
                }
            }
            self.functions[function_index].calls = calls.into_iter().collect();
        }

        let mut coverage = Coverage {
            total: self.classes.len(),
            ..Coverage::default()
        };
        for &class in &self.classes {
            match class {
                CODE => coverage.code += 1,
                DATA => coverage.data += 1,
                SUSPECT => coverage.suspect += 1,
                COPIED => coverage.copied_code += 1,
                _ => coverage.unknown += 1,
            }
        }

        let mut unresolved: Vec<Unresolved> = self.unresolved.into_values().collect();
        unresolved.sort_by(|left, right| {
            left.address
                .cmp(&right.address)
                .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
                .then_with(|| left.detail.cmp(&right.detail))
        });

        let warnings = self
            .warnings
            .into_iter()
            .map(|(address, message)| Warning {
                address: (address != u32::MAX).then_some(address),
                message,
            })
            .collect();

        let copies = self.copies.into_values().collect();

        Analysis {
            rom_sha1: self.rom.sha1_hex(),
            rom_title: self.rom.title().to_owned(),
            rom_game_code: self.rom.game_code().to_owned(),
            rom_size: self.rom.len(),
            entry_point: self.rom.entry_point(),
            options: self.options,
            functions: self.functions,
            blocks: self.blocks,
            classes: self.classes,
            unresolved,
            warnings,
            copies,
            comments: self.comments,
            data_symbols: self.data_symbols,
            overlay: self.overlay,
            overlay_warnings: self.overlay_warnings,
            coverage,
        }
    }
}

/// Heuristic used to validate weak roots (pointer-table hits, literal pointers).
///
/// Follows at most [`WEAK_SEED_LOOKAHEAD`] instructions linearly and accepts the run only
/// when it reaches a **trusted terminator**: a return (`bx lr`, `pop {pc}`, `mov pc, lr`,
/// exception return), a load of `pc`, or a branch to itself. Conditional branches and
/// backwards `b` are not trusted because arbitrary data produces them constantly; the
/// ARM7TDMI decoder keeps reserved encodings as `Op::Undefined`, so a data run also trips
/// over an undefined encoding quickly.
fn looks_like_code(rom: &Rom, start: u32, mode: Mode) -> bool {
    let mut address = start;
    let mut instructions = 0usize;
    let mut always = 0usize;
    let mut jumps = 0usize;
    let mut visited = std::collections::BTreeSet::new();
    for _ in 0..WEAK_SEED_LOOKAHEAD {
        if !visited.insert(address) {
            // A loop that never reaches a trusted terminator is not evidence of code.
            return false;
        }
        if address % alignment(mode) != 0 {
            return false;
        }
        let Some(offset) = rom.offset_of(address) else {
            return false;
        };
        let available = rom.bytes().get(offset..).unwrap_or_default();
        let length = available.len().min(4);
        if length == 0 {
            return false;
        }
        let mut raw = [0u8; 4];
        raw[..length].copy_from_slice(&available[..length]);
        let Ok(decoded) = decode(mode, &raw[..length], address) else {
            return false;
        };
        if decoded.instruction.condition == Condition::Nv || decoded.instruction.is_undefined() {
            return false;
        }
        if instructions == 0 && decoded.instruction.condition != Condition::Al {
            // Pointer tables decode as condition-`EQ` ARM instructions; a real function
            // begins with an unconditional instruction.
            return false;
        }
        instructions += 1;
        if decoded.instruction.condition == Condition::Al {
            always += 1;
        }
        if trusted_terminator(&decoded.instruction, address) {
            // ARM code is overwhelmingly unconditional; data words have arbitrary
            // condition fields, so a low `al` share is the tell.
            return arm_condition_share_ok(always, instructions, mode);
        }
        // Jump tables commonly use small case blocks that end in a forward `b` to a shared
        // epilogue. Follow that edge instead of walking into the next case block; otherwise
        // every such table target looks like an endless run and is rejected.
        if let Op::Branch {
            target,
            link: false,
        } = decoded.instruction.op
        {
            if decoded.instruction.condition.is_always() && target > address {
                jumps += 1;
                if jumps > 8 {
                    return false;
                }
                address = target;
                continue;
            }
        }
        address = address.wrapping_add(u32::from(decoded.size));
    }
    false
}

/// Whether the decoded run looks like compiler output rather than data.
///
/// ARM instructions in compiled code are almost always unconditional; random 32-bit words
/// carry a uniformly distributed condition field. Three quarters is far above what data
/// produces and comfortably below what real code does.
fn arm_condition_share_ok(always: usize, total: usize, mode: Mode) -> bool {
    match mode {
        Mode::Arm => total > 0 && always * 4 >= total * 3,
        // Thumb instructions are unconditional except `b<cond>`, so the check carries no
        // signal and must not reject valid code.
        Mode::Thumb => total > 0,
    }
}

/// Whether an instruction does something a table of numbers would not.
fn is_code_event(instruction: &Instruction) -> bool {
    !matches!(
        instruction.op,
        Op::DataProcessing(_)
            | Op::Extend { .. }
            | Op::Mrs { .. }
            | Op::Msr { .. }
            | Op::Multiply(_)
            | Op::MultiplyLong(_)
    )
}

/// Whether an instruction is strong evidence that a linear run is real code.
///
/// Only unconditional instructions count: data decoded as ARM is full of conditional
/// `ldm {…pc}` and self-branches, while compiled returns are unconditional.
fn trusted_terminator(instruction: &Instruction, address: u32) -> bool {
    if !instruction.condition.is_always() {
        return false;
    }
    match instruction.op {
        // A branch to itself is the compiled `for (;;) {}`; a branch that goes backwards
        // or to a conditional target is far too common in random data to be evidence.
        Op::Branch {
            target,
            link: false,
        } => target == address,
        Op::BranchExchange { .. } => true,
        Op::DataProcessing(data) => {
            if data.rd != Reg::PC {
                return false;
            }
            let returns_to_lr = matches!(
                data.operand2,
                Operand2::Register {
                    rm: Reg::LR,
                    shift: None
                }
            );
            let exception_return = data.set_flags && data.rn == Reg::LR;
            returns_to_lr || exception_return
        }
        Op::SingleTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::BlockTransfer(transfer) => transfer.load && transfer.registers & (1 << 15) != 0,
        _ => false,
    }
}

/// Whether a single transfer is the `ldr pc, [pc, rN, lsl #2]` dispatch idiom.
fn is_pointer_table(transfer: &SingleTransfer) -> bool {
    transfer.load
        && !transfer.byte
        && transfer.rn == Reg::PC
        && transfer.rd == Reg::PC
        && transfer.addressing == Addressing::Offset
        && transfer.add
        && matches!(
            transfer.offset,
            Operand2::Register {
                shift: Some(shift),
                ..
            } if shift.kind == ShiftKind::Lsl && shift.amount == ShiftAmount::Immediate(2)
        )
}
