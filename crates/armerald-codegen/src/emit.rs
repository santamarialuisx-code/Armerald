//! The emitter: turns an [`Analysis`] into the Rust module described in the crate docs.
//!
//! Everything in here is deterministic: functions and blocks are visited in address order,
//! every generated collection is sorted, and no hash-map iteration reaches the output.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use armerald_analyze::{
    Analysis, AnalyzedBlock, AnalyzedFunction, EdgeKind, InstructionAt, Terminator,
};
use armerald_arm::{
    Addressing, AluOp, BlockMode, BlockTransfer, Condition, DataProcessing, HalfwordKind,
    HalfwordOffset, HalfwordTransfer, Instruction, Mode, Op, Operand2, PsrOperand, Reg, Shift,
    ShiftAmount, ShiftKind, SingleTransfer,
};
use armerald_core::{ROM_BASE, Rom};

use crate::{CodegenError, CodegenOptions, EmittedModule};

/// Indentation increment.
const INDENT: usize = 4;

/// The function that starts the generated module.
const HEADER_ENTRY: u32 = ROM_BASE;

/// A function the module defines.
#[derive(Debug, Clone)]
struct Slot {
    /// Rust identifier (`f_…`).
    name: String,
    /// Position in the analysis function list.
    function_index: usize,
}

/// Aggregates used for the module header.
#[derive(Debug, Default)]
struct Totals {
    functions: usize,
    blocks: usize,
    instructions: usize,
    folded: usize,
}

/// Emits the whole module.
pub(crate) fn emit(
    analysis: &Analysis,
    rom: &Rom,
    options: &CodegenOptions,
) -> Result<EmittedModule, CodegenError> {
    let slots = build_slots(analysis);
    let owners = build_block_owners(analysis);

    let entry_address = find_entry(analysis)?;
    let entry_slot = slots
        .get(&entry_address)
        .ok_or(CodegenError::MissingEntry {
            address: entry_address,
        })?;
    let return_addresses = collect_return_addresses(analysis);

    let mut source = String::with_capacity(4 * 1024 * 1024);
    write_header(
        &mut source,
        analysis,
        &slots,
        &owners,
        entry_address,
        entry_slot,
    );

    let mut totals = Totals::default();
    let mut warnings: Vec<String> = Vec::new();

    for slot in slots.values() {
        let function = &analysis.functions()[slot.function_index];
        let mut emitter = Emitter::new(analysis, rom, options, &slots, &owners, function);
        emitter.render();
        source.push_str(&emitter.tables);
        source.push_str(&emitter.out);
        totals.functions += 1;
        totals.blocks += function.blocks.len();
        totals.instructions += function.instruction_count;
        totals.folded += emitter.folded;
        warnings.extend(emitter.warnings);
    }

    write_dispatcher(&mut source, &slots, &owners, &return_addresses);
    write_entry(&mut source, entry_address, &entry_slot.name);
    write_epilogue(&mut source, &totals);

    warnings.sort();
    warnings.dedup();

    Ok(EmittedModule {
        source,
        function_count: totals.functions,
        block_count: totals.blocks,
        instruction_count: totals.instructions,
        folded_loads: totals.folded,
        warnings,
    })
}

/// Builds the address → function table, with collision-free Rust names.
fn build_slots(analysis: &Analysis) -> BTreeMap<u32, Slot> {
    let mut functions: Vec<(usize, &AnalyzedFunction)> =
        analysis.functions().iter().enumerate().collect();
    functions.sort_by_key(|(_, function)| function.address);

    let mut used_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut slots = BTreeMap::new();
    for (function_index, function) in functions {
        let base = rust_name(function.symbol());
        let mut name = base.clone();
        if used_names.contains(&name) {
            name = format!("{base}_{:08X}", function.address);
            let mut suffix = 2;
            while used_names.contains(&name) {
                name = format!("{base}_{:08X}_{suffix}", function.address);
                suffix += 1;
            }
        }
        used_names.insert(name.clone());
        slots.insert(
            function.address,
            Slot {
                name,
                function_index,
            },
        );
    }
    slots
}

/// The address → owning-function map used by the runtime dispatcher.
fn build_block_owners(analysis: &Analysis) -> BTreeMap<u32, u32> {
    let mut owners = BTreeMap::new();
    for function in analysis.functions() {
        for &block_index in &function.blocks {
            if let Some(block) = analysis.blocks().get(block_index) {
                owners.entry(block.address).or_insert(function.address);
            }
        }
    }
    owners
}

/// Every address that follows a call instruction: the values a return can carry.
///
/// Thumb code often returns with `pop {rN}; bx rN` instead of `pop {pc}` or `bx lr`, which
/// a static CFG cannot prove. A computed branch to one of these addresses is a return, and
/// the generated code returns from the function instead of dispatching into the middle of
/// a block.
fn collect_return_addresses(analysis: &Analysis) -> std::collections::BTreeSet<u32> {
    let mut returns = std::collections::BTreeSet::new();
    for function in analysis.functions() {
        for &block_index in &function.blocks {
            let Some(block) = analysis.blocks().get(block_index) else {
                continue;
            };
            for instruction in &block.instructions {
                // `bl` writes the return address itself.
                if matches!(instruction.instruction.op, Op::Branch { link: true, .. }) {
                    returns.insert(instruction.end());
                }
                // `mov lr, pc; bx rN` (or any indirect call that sets lr explicitly) comes
                // back to the instruction after the `bx`. Recording it here lets the
                // interpreter hand a returning callee back to the generated block instead of
                // interpreting the rest of the block (and eventually the whole game).
                if matches!(instruction.instruction.op, Op::BranchExchange { .. }) {
                    returns.insert(instruction.end());
                }
            }
        }
    }
    returns
}

/// Makes a Rust identifier out of an overlay name.
fn rust_name(symbol: &str) -> String {
    let mut name = String::with_capacity(symbol.len() + 2);
    name.push_str("f_");
    for character in symbol.chars() {
        if character.is_ascii_alphanumeric() || character == '_' {
            name.push(character);
        } else {
            name.push('_');
        }
    }
    if !name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
    {
        name.insert(0, '_');
    }
    name
}

/// Picks the function generated code starts at: the header entry point, or the reset
/// branch when the two coincide (they do in this cartridge: `b 0x08000204`).
fn find_entry(analysis: &Analysis) -> Result<u32, CodegenError> {
    if analysis.function_at(analysis.entry_point()).is_some() {
        return Ok(analysis.entry_point());
    }
    if analysis.function_at(HEADER_ENTRY).is_some() {
        return Ok(HEADER_ENTRY);
    }
    Err(CodegenError::MissingEntry {
        address: analysis.entry_point(),
    })
}

fn write_header(
    source: &mut String,
    analysis: &Analysis,
    slots: &BTreeMap<u32, Slot>,
    owners: &BTreeMap<u32, u32>,
    entry_address: u32,
    entry_slot: &Slot,
) {
    let _ = writeln!(
        source,
        "// Generated by armerald-codegen from cartridge sha1 {}.",
        analysis.rom_sha1()
    );
    let _ = writeln!(
        source,
        "// {} functions, {} basic blocks, {} instructions, {} distinct blocks.",
        slots.len(),
        owners.len(),
        analysis
            .functions()
            .iter()
            .map(|function| function.instruction_count)
            .sum::<usize>(),
        owners.len()
    );
    let _ = writeln!(
        source,
        "// Do not edit: regenerate with `armerald emit` or the build script."
    );
    let _ = writeln!(source);
    let _ = writeln!(source, "use armerald_rt::{{Cpu, Step}};");
    let _ = writeln!(source);
    let _ = writeln!(source, "pub const IS_PLACEHOLDER: bool = false;");
    let _ = writeln!(
        source,
        "pub const ROM_SHA1: &str = {:?};",
        analysis.rom_sha1()
    );
    let _ = writeln!(
        source,
        "pub const ENTRY_ADDRESS: u32 = {entry_address:#010X}u32;"
    );
    let _ = writeln!(
        source,
        "pub const ENTRY_FUNCTION: &str = {:?};",
        entry_slot.name
    );
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// The shape every recompiled function has: registers in, stop out."
    );
    let _ = writeln!(source, "pub type GeneratedFunction = fn(&mut Cpu) -> Step;");
}

fn write_epilogue(source: &mut String, totals: &Totals) {
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "pub const RECOMPILED_FUNCTIONS: usize = {};",
        totals.functions
    );
    let _ = writeln!(
        source,
        "pub const RECOMPILED_BLOCKS: usize = {};",
        totals.blocks
    );
    let _ = writeln!(
        source,
        "pub const RECOMPILED_INSTRUCTIONS: usize = {};",
        totals.instructions
    );
    let _ = writeln!(source, "pub const FOLDED_LOADS: usize = {};", totals.folded);
}

fn write_dispatcher(
    source: &mut String,
    slots: &BTreeMap<u32, Slot>,
    owners: &BTreeMap<u32, u32>,
    return_addresses: &std::collections::BTreeSet<u32>,
) {
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// Every analysed basic block, mapped to the function that owns it."
    );
    let _ = writeln!(
        source,
        "/// Block granularity is deliberate: an indirect branch may legally target an address"
    );
    let _ = writeln!(
        source,
        "/// inside a function (a computed return address, a computed switch target), and the"
    );
    let _ = writeln!(
        source,
        "/// owning function resumes at the right block through `cpu.pc`."
    );
    let _ = writeln!(
        source,
        "pub static DISPATCH_BLOCKS: &[(u32, GeneratedFunction)] = &["
    );
    for (&address, &owner) in owners {
        if let Some(slot) = slots.get(&owner) {
            let _ = writeln!(source, "    ({address:#010X}u32, {}),", slot.name);
        }
    }
    let _ = writeln!(source, "];");
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// Addresses that follow a call instruction: the values a return can carry."
    );
    let _ = writeln!(
        source,
        "/// A computed branch to one of them is a return, even when the CFG could not prove it."
    );
    let _ = writeln!(source, "pub static RETURN_ADDRESSES: &[u32] = &[");
    for address in return_addresses {
        let _ = writeln!(source, "    {address:#010X}u32,");
    }
    let _ = writeln!(source, "];");
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// Whether `address` follows a call instruction and can therefore be a return target."
    );
    let _ = writeln!(source, "pub fn is_return_address(address: u32) -> bool {{");
    let _ = writeln!(
        source,
        "    RETURN_ADDRESSES.binary_search(&address).is_ok()"
    );
    let _ = writeln!(source, "}}");
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// Routes an indirect transfer to the function that owns the destination block."
    );
    let _ = writeln!(
        source,
        "/// A destination that is not recompiled is counted and surfaced as `Stop::Unresolved`;"
    );
    let _ = writeln!(
        source,
        "/// a later milestone can plug an interpreter in here without changing generated code."
    );
    let _ = writeln!(
        source,
        "pub fn dispatch(cpu: &mut Cpu, target: u32, thumb: bool) -> Step {{"
    );
    let _ = writeln!(
        source,
        "    if target == armerald_rt::IRQ_RETURN_SENTINEL {{"
    );
    let _ = writeln!(source, "        return Ok(());");
    let _ = writeln!(source, "    }}");
    let _ = writeln!(source, "    let address = target & !1;");
    let _ = writeln!(
        source,
        "    match DISPATCH_BLOCKS.binary_search_by_key(&address, |&(block, _)| block) {{"
    );
    let _ = writeln!(source, "        Ok(index) => {{");
    let _ = writeln!(source, "            cpu.note_indirect();");
    let _ = writeln!(source, "            cpu.pc = address;");
    let _ = writeln!(source, "            (DISPATCH_BLOCKS[index].1)(cpu)");
    let _ = writeln!(source, "        }}");
    let _ = writeln!(source, "        Err(_) => {{");
    let _ = writeln!(source, "            match cpu.interpret(target, thumb) {{");
    let _ = writeln!(
        source,
        "                Ok(armerald_rt::InterpretOutcome::Return) => Ok(()),"
    );
    let _ = writeln!(
        source,
        "                Ok(armerald_rt::InterpretOutcome::Jump {{ address, thumb }}) => {{"
    );
    let _ = writeln!(
        source,
        "                    if is_return_address(address & !1) {{"
    );
    let _ = writeln!(source, "                        Ok(())");
    let _ = writeln!(source, "                    }} else {{");
    let _ = writeln!(
        source,
        "                        dispatch(cpu, address, thumb)"
    );
    let _ = writeln!(source, "                    }}");
    let _ = writeln!(source, "                }}");
    let _ = writeln!(source, "                Err(stop) => Err(stop),");
    let _ = writeln!(source, "            }}");
    let _ = writeln!(source, "        }}");
    let _ = writeln!(source, "    }}");
    let _ = writeln!(source, "}}");
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// Whether `address` starts a recompiled basic block (used by the acceptance trace)."
    );
    let _ = writeln!(
        source,
        "pub fn is_recompiled_address(address: u32) -> bool {{"
    );
    let _ = writeln!(source, "    let address = address & !1;");
    let _ = writeln!(
        source,
        "    DISPATCH_BLOCKS.binary_search_by_key(&address, |&(block, _)| block).is_ok()"
    );
    let _ = writeln!(source, "}}");
}

fn write_entry(source: &mut String, entry_address: u32, entry_function: &str) {
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// The game's interrupt handler: the BIOS dispatcher jumps to the pointer at `0x03007FFC`."
    );
    let _ = writeln!(source, "pub fn irq(cpu: &mut Cpu) -> Step {{");
    let _ = writeln!(source, "    let handler = cpu.read32(0x0300_7FFC);");
    let _ = writeln!(source, "    if handler == 0 {{");
    let _ = writeln!(source, "        return Ok(());");
    let _ = writeln!(source, "    }}");
    let _ = writeln!(source, "    dispatch(cpu, handler, false)");
    let _ = writeln!(source, "}}");
    let _ = writeln!(source);
    let _ = writeln!(
        source,
        "/// Starts execution at the cartridge entry point, or resumes at the current PC."
    );
    let _ = writeln!(source, "pub fn entry(cpu: &mut Cpu) -> Step {{");
    let _ = writeln!(source, "    cpu.set_irq_handler(irq);");
    let _ = writeln!(
        source,
        "    cpu.set_code_checks(is_recompiled_address, is_return_address);"
    );
    let _ = writeln!(source, "    if cpu.pc == 0 {{");
    let _ = writeln!(source, "        cpu.pc = {entry_address:#010X}u32;");
    let _ = writeln!(source, "        {entry_function}(cpu)");
    let _ = writeln!(source, "    }} else {{");
    let _ = writeln!(source, "        dispatch(cpu, cpu.pc, cpu.is_thumb())");
    let _ = writeln!(source, "    }}");
    let _ = writeln!(source, "}}");
}

/// PC value visible to an instruction, including the pipeline offset.
fn pc_value(address: u32, mode: Mode) -> u32 {
    match mode {
        Mode::Arm => address.wrapping_add(8),
        // Thumb PC-relative operands are word-aligned before the offset is applied.
        Mode::Thumb => address.wrapping_add(4) & !3,
    }
}

/// Normalises the three cartridge mirrors onto `0x08000000`.
fn normalize_rom_address(address: u32) -> Option<u32> {
    match address {
        0x0800_0000..=0x0DFF_FFFF => Some(ROM_BASE | (address & 0x01FF_FFFF)),
        _ => None,
    }
}

/// Which register receives the PC value of a block transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PcLoad {
    /// PC is not transferred.
    None,
    /// PC is transferred but the value is discarded (a return).
    Discard,
    /// PC is transferred into the `target` local (an indirect jump).
    Target,
}

/// One recompiled function being rendered.
struct Emitter<'a> {
    analysis: &'a Analysis,
    rom: &'a Rom,
    options: &'a CodegenOptions,
    slots: &'a BTreeMap<u32, Slot>,
    owners: &'a BTreeMap<u32, u32>,
    function: &'a AnalyzedFunction,
    /// Block address → index in `analysis.blocks()`.
    blocks: BTreeMap<u32, usize>,
    /// Instruction set of the block being rendered.
    mode: Mode,
    /// Static jump tables emitted before the function.
    tables: String,
    /// The function itself.
    out: String,
    indent: usize,
    folded: usize,
    warnings: Vec<String>,
}

impl<'a> Emitter<'a> {
    fn new(
        analysis: &'a Analysis,
        rom: &'a Rom,
        options: &'a CodegenOptions,
        slots: &'a BTreeMap<u32, Slot>,
        owners: &'a BTreeMap<u32, u32>,
        function: &'a AnalyzedFunction,
    ) -> Self {
        let mut blocks = BTreeMap::new();
        for &block_index in &function.blocks {
            if let Some(block) = analysis.blocks().get(block_index) {
                blocks.insert(block.address, block_index);
            }
        }
        Self {
            analysis,
            rom,
            options,
            slots,
            owners,
            function,
            blocks,
            mode: Mode::Arm,
            tables: String::new(),
            out: String::new(),
            indent: 0,
            folded: 0,
            warnings: Vec::new(),
        }
    }

    fn line(&mut self, text: impl AsRef<str>) {
        for _ in 0..self.indent {
            self.out.push(' ');
        }
        self.out.push_str(text.as_ref());
        self.out.push('\n');
    }

    fn render(&mut self) {
        let analysis = self.analysis;
        let function = self.function;
        let mut ordered: Vec<&AnalyzedBlock> = function
            .blocks
            .iter()
            .filter_map(|&index| analysis.blocks().get(index))
            .collect();
        ordered.sort_by_key(|block| block.address);

        self.render_jump_tables(&ordered);

        let name = &self.slots[&self.function.address].name;
        let _ = writeln!(
            self.out,
            "\n/// Recompiled function at {:#010X} ({} blocks, {} instructions).",
            self.function.address,
            ordered.len(),
            self.function.instruction_count
        );
        let _ = writeln!(self.out, "#[allow(clippy::too_many_lines)]");
        let _ = writeln!(self.out, "pub fn {name}(cpu: &mut Cpu) -> Step {{");
        self.indent = INDENT;
        self.line("'dispatch: loop {");
        self.indent += INDENT;
        self.line("match cpu.pc {");
        self.indent += INDENT;

        for block in &ordered {
            self.render_block(block);
        }

        self.line("_ => {");
        self.indent += INDENT;
        self.line("let pc = cpu.pc;");
        self.line(
            "return Err(cpu.fault(pc, \"execution entered a block outside this function\"));",
        );
        self.indent -= INDENT;
        self.line("}");
        self.indent -= INDENT;
        self.line("}");
        self.indent -= INDENT;
        self.line("}");
        self.indent = 0;
        self.line("}");
    }

    fn render_jump_tables(&mut self, blocks: &[&AnalyzedBlock]) {
        let mut rendered = false;
        for block in blocks {
            if !matches!(block.terminator, Terminator::JumpTable { .. }) {
                continue;
            }
            let Some((_, targets)) = jump_table_info(block) else {
                continue;
            };
            if !self.options.emit_dispatch_tables {
                continue;
            }
            if !rendered {
                self.tables.push('\n');
                rendered = true;
            }
            let _ = writeln!(
                self.tables,
                "/// Jump-table targets of the block at {:#010X}.",
                block.address
            );
            let _ = write!(
                self.tables,
                "static {}: &[u32] = &[",
                jump_table_name(block.address)
            );
            for target in &targets {
                let _ = write!(self.tables, "{target:#010X}u32, ");
            }
            self.tables.push_str("];\n");
        }
    }

    fn render_block(&mut self, block: &AnalyzedBlock) {
        self.mode = block.mode;
        self.line(format!("{:#010X} => {{", block.address));
        self.indent += INDENT;
        if block.instructions.is_empty() {
            self.emit_fault(block.address, "empty basic block");
        } else {
            self.line(format!("cpu.advance({})?;", block.instructions.len()));
            let last_index = block.instructions.len() - 1;
            for instruction in &block.instructions[..last_index] {
                self.lower_instruction(instruction, block.mode);
            }
            self.lower_terminator(block);
        }
        self.indent -= INDENT;
        self.line("}");
    }

    // -- control flow ------------------------------------------------------------------

    fn transition(&mut self, target: u32) {
        if self.blocks.contains_key(&target) {
            self.line(format!("cpu.pc = {target:#010X}u32;"));
            self.line("continue 'dispatch;");
            return;
        }
        self.tail_call(target);
    }

    fn tail_call(&mut self, target: u32) {
        self.line(format!("cpu.pc = {target:#010X}u32;"));
        if let Some(owner) = self.owners.get(&target) {
            if let Some(slot) = self.slots.get(owner) {
                self.line(format!("return {}(cpu);", slot.name));
                return;
            }
        }
        let thumb = self.mode == Mode::Thumb;
        self.line(format!("return dispatch(cpu, {target:#010X}u32, {thumb});"));
    }

    fn emit_call(&mut self, target: u32, return_address: u32) {
        // Thumb `bl` marks the return address as Thumb in bit 0 of LR; the epilogues the
        // game uses (`pop {r0}; bx r0`) rely on it to stay in Thumb state.
        if self.mode == Mode::Thumb {
            self.line(format!("cpu.regs[14] = {return_address:#010X}u32 | 1;"));
        } else {
            self.line(format!("cpu.regs[14] = {return_address:#010X}u32;"));
        }
        self.line("cpu.note_call();");
        self.line(format!("cpu.pc = {target:#010X}u32;"));
        if let Some(owner) = self.owners.get(&target) {
            if let Some(slot) = self.slots.get(owner) {
                self.line(format!("{}(cpu)?;", slot.name));
                return;
            }
        }
        let thumb = self.mode == Mode::Thumb;
        self.line(format!("dispatch(cpu, {target:#010X}u32, {thumb})?;"));
    }

    fn emit_fault(&mut self, address: u32, reason: &str) {
        self.line(format!("let pc = {address:#010X}u32;"));
        self.line(format!("return Err(cpu.fault(pc, {reason:?}));"));
    }

    fn open_condition(&mut self, condition: Condition) {
        if condition.is_always() {
            return;
        }
        let code = condition.code();
        self.line(format!("if cpu.cond({code}) {{"));
        self.indent += INDENT;
    }

    fn close_condition(&mut self, condition: Condition) {
        if condition.is_always() {
            return;
        }
        self.indent -= INDENT;
        self.line("}");
    }

    fn lower_terminator(&mut self, block: &AnalyzedBlock) {
        let mode = block.mode;
        let last = block.instructions.last().copied();
        match &block.terminator {
            Terminator::Return => {
                if let Some(last) = last {
                    self.return_body(&last, mode);
                }
                self.line("return Ok(());");
            }
            Terminator::ConditionalReturn { fallthrough } => {
                let condition = last.map_or(Condition::Al, |last| last.instruction.condition);
                self.open_condition(condition);
                if let Some(last) = last {
                    self.return_body(&last, mode);
                }
                self.line("return Ok(());");
                self.close_condition(condition);
                self.transition(*fallthrough);
            }
            Terminator::Branch { target } => {
                let after = last.map_or(block.address, |last| last.end());
                let condition = last.map_or(Condition::Al, |last| last.instruction.condition);
                self.open_condition(condition);
                if let Some(last) = last {
                    self.branch_body(&last, mode);
                }
                self.transition(*target);
                if !condition.is_always() {
                    self.close_condition(condition);
                    self.transition(after);
                }
            }
            Terminator::ConditionalBranch {
                target,
                fallthrough,
            } => {
                let condition = last.map_or(Condition::Al, |last| last.instruction.condition);
                self.open_condition(condition);
                if let Some(last) = last {
                    self.branch_body(&last, mode);
                }
                self.transition(*target);
                self.close_condition(condition);
                self.transition(*fallthrough);
            }
            Terminator::TailCall { target } => {
                let condition = last.map_or(Condition::Al, |last| last.instruction.condition);
                self.open_condition(condition);
                if let Some(last) = last {
                    self.branch_body(&last, mode);
                }
                self.tail_call(*target);
                self.close_condition(condition);
                if !condition.is_always() {
                    let after = last.map_or(block.address, |last| last.end());
                    self.transition(after);
                }
            }
            Terminator::Indirect { .. } => {
                let condition = last.map_or(Condition::Al, |last| last.instruction.condition);
                self.open_condition(condition);
                let mut computed = true;
                if let Some(last) = last {
                    computed = self.indirect_target(&last, mode);
                }
                if computed {
                    let address = last.map_or(block.address, |last| last.address);
                    let thumb = match last.map(|last| last.instruction.op) {
                        Some(Op::BranchExchange { .. }) => false,
                        _ => mode == Mode::Thumb,
                    };
                    self.line("if is_return_address(target & !1) {");
                    self.indent += INDENT;
                    self.line("return Ok(());");
                    self.indent -= INDENT;
                    self.line("}");
                    self.line(format!("cpu.pc = {address:#010X}u32;"));
                    self.line(format!("return dispatch(cpu, target, {thumb});"));
                }
                self.close_condition(condition);
                if !condition.is_always() {
                    let after = last.map_or(block.address, |last| last.end());
                    self.transition(after);
                }
            }
            Terminator::JumpTable { entries } => {
                let condition = last.map_or(Condition::Al, |last| last.instruction.condition);
                self.open_condition(condition);
                self.jump_table_body(block, last, *entries);
                self.close_condition(condition);
                if !condition.is_always() {
                    let after = last.map_or(block.address, |last| last.end());
                    self.transition(after);
                }
            }
            Terminator::Fallthrough => {
                if let Some(last) = last {
                    self.lower_instruction(&last, mode);
                }
                match block
                    .successors
                    .iter()
                    .find(|successor| successor.kind == EdgeKind::Fallthrough)
                {
                    Some(successor) => self.transition(successor.address),
                    None => self.emit_fault(block.address, "fall-through block has no successor"),
                }
            }
            Terminator::DataBoundary => {
                if let Some(last) = last {
                    self.lower_instruction(&last, mode);
                }
                let address = last.map_or(block.address, |last| last.end());
                self.emit_fault(address, "control flow fell into data");
            }
            Terminator::Undefined { raw } => {
                if let Some(last) = last {
                    self.lower_instruction(&last, mode);
                }
                let address = last.map_or(block.address, |last| last.end());
                let _ = raw;
                self.emit_fault(address, "control flow reached an undefined encoding");
            }
            Terminator::OutsideImage => {
                if let Some(last) = last {
                    self.lower_instruction(&last, mode);
                }
                let address = last.map_or(block.address, |last| last.end());
                self.emit_fault(address, "control flow left the cartridge image");
            }
            Terminator::Limit => {
                if let Some(last) = last {
                    self.lower_instruction(&last, mode);
                }
                self.emit_fault(block.address, "basic block hit the instruction limit");
            }
        }
    }

    /// Side effects of the instruction that ends a block with an outward edge (loads that
    /// write back a base register, exception returns), without the branch itself.
    fn branch_body(&mut self, last: &InstructionAt, mode: Mode) {
        match last.instruction.op {
            Op::DataProcessing(data) if data.set_flags => self.line("cpu.exception_return();"),
            Op::SingleTransfer(transfer) if transfer.load && transfer.rd == Reg::PC => {
                let (_, writeback) = self.compute_transfer_address(
                    last,
                    mode,
                    transfer.rn,
                    &transfer.offset,
                    transfer.add,
                    transfer.addressing,
                );
                if let Some(writeback) = writeback {
                    if transfer.rn != Reg::PC {
                        self.line(format!("cpu.regs[{}] = {writeback};", transfer.rn.index()));
                    }
                }
            }
            Op::BlockTransfer(transfer) if transfer.load && transfer.registers & (1 << 15) != 0 => {
                let _ = self.block_transfer_body(last, mode, &transfer, PcLoad::Discard);
            }
            _ => {}
        }
    }

    /// Side effects of a return instruction; the caller emits the actual `return`.
    fn return_body(&mut self, last: &InstructionAt, mode: Mode) {
        match last.instruction.op {
            Op::BlockTransfer(transfer) => {
                self.block_transfer_body(last, mode, &transfer, PcLoad::Discard);
                if transfer.psr_or_user {
                    self.line("cpu.exception_return();");
                }
            }
            Op::DataProcessing(data) if data.set_flags => self.line("cpu.exception_return();"),
            Op::SingleTransfer(transfer) if transfer.load && transfer.rd == Reg::PC => {
                let (_, writeback) = self.compute_transfer_address(
                    last,
                    mode,
                    transfer.rn,
                    &transfer.offset,
                    transfer.add,
                    transfer.addressing,
                );
                if let Some(writeback) = writeback {
                    if transfer.rn != Reg::PC {
                        self.line(format!("cpu.regs[{}] = {writeback};", transfer.rn.index()));
                    }
                }
            }
            _ => {}
        }
    }

    fn jump_table_body(
        &mut self,
        block: &AnalyzedBlock,
        last: Option<InstructionAt>,
        entries: u32,
    ) {
        let Some((index, targets)) = jump_table_info(block) else {
            self.emit_fault(block.address, "unrecognised jump-table idiom");
            return;
        };
        if targets.len() != entries as usize {
            self.warnings.push(format!(
                "jump table at {:#010X} has {} targets for {} followed entries",
                block.address,
                targets.len(),
                entries
            ));
        }
        self.line(format!("let index = cpu.regs[{}] as usize;", index.index()));
        if self.options.emit_dispatch_tables {
            self.line(format!(
                "match {}.get(index) {{",
                jump_table_name(block.address)
            ));
            self.indent += INDENT;
            self.line("Some(&target) => {");
            self.indent += INDENT;
            self.line(format!(
                "cpu.pc = {:#010X}u32;",
                last.map_or(block.address, |last| last.address)
            ));
            self.line("return dispatch(cpu, target, false);");
            self.indent -= INDENT;
            self.line("}");
            self.line("None => {");
            self.indent += INDENT;
            self.emit_fault(block.address, "jump table index out of range");
            self.indent -= INDENT;
            self.line("}");
            self.indent -= INDENT;
            self.line("}");
        } else {
            // No static table: read the entry through the bus and decode the idiom.
            let last_instruction = last.map(|last| last.instruction.op);
            match last_instruction {
                Some(Op::SingleTransfer(_)) => {
                    let base =
                        pc_value(last.map_or(block.address, |last| last.address), Mode::Arm) & !3;
                    self.line(format!(
                        "let address = {base:#010X}u32.wrapping_add((index as u32) * 4);"
                    ));
                    self.line("let target = cpu.read32(address);");
                }
                _ => {
                    let address = last.map_or(block.address, |last| last.address);
                    let base = address.wrapping_add(8);
                    self.line(format!(
                        "let entry = {base:#010X}u32.wrapping_add((index as u32) * 4);"
                    ));
                    self.line("let word = cpu.read32(entry);");
                    self.line("let offset = (((word as i32) << 8) >> 6) as u32;");
                    self.line("let target = entry.wrapping_add(8).wrapping_add(offset);");
                }
            }
            self.line(format!("cpu.pc = {:#010X}u32;", block.address));
            self.line("return dispatch(cpu, target, false);");
        }
    }

    // -- instruction lowering ----------------------------------------------------------

    fn lower_instruction(&mut self, at: &InstructionAt, mode: Mode) {
        let condition = at.instruction.condition;
        self.open_condition(condition);
        match at.instruction.op {
            Op::DataProcessing(data) => self.data_processing(at, mode, data),
            Op::Branch { target, link } => {
                if link {
                    let return_address = at.end();
                    self.emit_call(
                        normalize_rom_address(target).unwrap_or(target),
                        return_address,
                    );
                } else {
                    self.emit_fault(at.address, "unconditional branch outside a terminator");
                }
            }
            Op::BranchExchange { .. } => {
                self.emit_fault(at.address, "branch exchange outside a terminator");
            }
            Op::SingleTransfer(transfer) => self.single_transfer(at, mode, &transfer),
            Op::HalfwordTransfer(transfer) => self.halfword_transfer(at, mode, &transfer),
            Op::BlockTransfer(transfer) => {
                let _ = self.block_transfer_body(at, mode, &transfer, PcLoad::None);
            }
            Op::Multiply(multiply) => self.multiply(at, mode, &multiply),
            Op::MultiplyLong(multiply) => self.multiply_long(at, mode, &multiply),
            Op::Swap { byte, rd, rm, rn } => self.swap(at, mode, byte, rd, rm, rn),
            Op::Extend { kind, rd, rm } => {
                let source = self.reg_expr(rm, at, mode);
                let value = match kind {
                    armerald_arm::ExtensionKind::ZeroByte => format!("(({source}) & 0xFF)"),
                    armerald_arm::ExtensionKind::ZeroHalfword => format!("(({source}) & 0xFFFF)"),
                    armerald_arm::ExtensionKind::SignByte => {
                        format!("((({source}) as u8 as i8) as i32 as u32)")
                    }
                    armerald_arm::ExtensionKind::SignHalfword => {
                        format!("((({source}) as u16 as i16) as i32 as u32)")
                    }
                };
                self.line(format!("cpu.regs[{}] = {value};", rd.index()));
            }
            Op::Mrs { rd, spsr } => {
                let call = if spsr { "read_spsr" } else { "read_cpsr" };
                self.line(format!("cpu.regs[{}] = cpu.{call}();", rd.index()));
            }
            Op::Msr {
                spsr,
                field_mask,
                operand,
            } => {
                let value = match operand {
                    PsrOperand::Register(register) => self.reg_expr(register, at, mode),
                    PsrOperand::Immediate(value) => format!("{value:#010X}u32"),
                };
                let call = if spsr { "write_spsr" } else { "write_cpsr" };
                self.line(format!("let value = {value};"));
                self.line(format!("cpu.{call}({field_mask:#04X}, value);"));
            }
            Op::SoftwareInterrupt { comment } => {
                self.line(format!("cpu.swi({comment:#X}, {:#010X}u32)?;", at.address));
            }
            Op::Coprocessor(_) => {
                self.emit_fault(at.address, "coprocessor instruction executed");
            }
            Op::Undefined { .. } => {
                self.emit_fault(at.address, "undefined instruction executed");
            }
            // `Op` is `#[non_exhaustive]`: a future operation must not silently pass.
            _ => self.emit_fault(at.address, "unhandled instruction class"),
        }
        self.close_condition(condition);
    }

    fn reg_expr(&self, register: Reg, at: &InstructionAt, mode: Mode) -> String {
        if register == Reg::PC {
            format!("{:#010X}u32", pc_value(at.address, mode))
        } else {
            format!("cpu.regs[{}]", register.index())
        }
    }

    /// Emits the second operand, returning its value expression and the carry expression.
    fn operand2(
        &mut self,
        operand: &Operand2,
        at: &InstructionAt,
        mode: Mode,
        need_carry: bool,
    ) -> (String, String) {
        match operand {
            Operand2::Immediate(value) => {
                let carry = if need_carry {
                    format!("Some((({value:#010X}u32 >> 31) != 0))")
                } else {
                    "None".to_owned()
                };
                (format!("{value:#010X}u32"), carry)
            }
            Operand2::Register { rm, shift: None } => {
                (self.reg_expr(*rm, at, mode), "None".to_owned())
            }
            Operand2::Register {
                rm,
                shift: Some(shift),
            } => {
                let kind = shift_kind_code(shift.kind);
                let value = self.reg_expr(*rm, at, mode);
                let (amount, register_shift) = match shift.amount {
                    ShiftAmount::Immediate(amount) => (format!("{amount}u32"), false),
                    ShiftAmount::Register(register) => {
                        (format!("cpu.regs[{}]", register.index()), true)
                    }
                };
                self.line(format!(
                    "let (op2, op2_carry) = armerald_rt::shift({kind}, {value}, {amount}, \
                     {register_shift}, cpu.c());"
                ));
                (
                    "op2".to_owned(),
                    if need_carry {
                        "op2_carry".to_owned()
                    } else {
                        "None".to_owned()
                    },
                )
            }
        }
    }

    fn data_processing(&mut self, at: &InstructionAt, mode: Mode, data: DataProcessing) {
        if data.rd == Reg::PC {
            self.emit_fault(at.address, "data processing writes pc outside a terminator");
            return;
        }
        let logical = matches!(
            data.op,
            AluOp::And
                | AluOp::Eor
                | AluOp::Orr
                | AluOp::Bic
                | AluOp::Mov
                | AluOp::Mvn
                | AluOp::Tst
                | AluOp::Teq
        );
        let (op2, carry) = self.operand2(&data.operand2, at, mode, data.set_flags && logical);
        let rn = self.reg_expr(data.rn, at, mode);
        let destination = format!("cpu.regs[{}]", data.rd.index());

        match data.op {
            AluOp::Mov | AluOp::Mvn => {
                let value = if data.op == AluOp::Mvn {
                    format!("(!({op2}))")
                } else {
                    op2
                };
                if data.set_flags {
                    self.line(format!("let result = {value};"));
                    self.line(format!("cpu.set_logic_flags(result, {carry});"));
                    self.line(format!("{destination} = result;"));
                } else {
                    self.line(format!("{destination} = {value};"));
                }
            }
            AluOp::And | AluOp::Eor | AluOp::Orr | AluOp::Bic => {
                let operator = match data.op {
                    AluOp::And => "&",
                    AluOp::Eor => "^",
                    AluOp::Orr => "|",
                    _ => "& !",
                };
                let value = if data.op == AluOp::Bic {
                    format!("({rn}) & (!({op2}))")
                } else {
                    format!("({rn}) {operator} ({op2})")
                };
                if data.set_flags {
                    self.line(format!("let result = {value};"));
                    self.line(format!("cpu.set_logic_flags(result, {carry});"));
                    self.line(format!("{destination} = result;"));
                } else {
                    self.line(format!("{destination} = {value};"));
                }
            }
            AluOp::Tst | AluOp::Teq => {
                let operator = if data.op == AluOp::Tst { "&" } else { "^" };
                self.line(format!("let result = ({rn}) {operator} ({op2});"));
                self.line(format!("cpu.set_logic_flags(result, {carry});"));
            }
            AluOp::Add => {
                if data.set_flags {
                    self.line(format!(
                        "{destination} = cpu.add_flags({rn}, {op2}, false);"
                    ));
                } else {
                    self.line(format!("{destination} = ({rn}).wrapping_add({op2});"));
                }
            }
            AluOp::Adc => {
                self.line("let carry = cpu.c();");
                if data.set_flags {
                    self.line(format!(
                        "{destination} = cpu.add_flags({rn}, {op2}, carry);"
                    ));
                } else {
                    self.line(format!(
                        "{destination} = ({rn}).wrapping_add({op2}).wrapping_add(carry as u32);"
                    ));
                }
            }
            AluOp::Sub => {
                if data.set_flags {
                    self.line(format!("{destination} = cpu.sub_flags({rn}, {op2}, true);"));
                } else {
                    self.line(format!("{destination} = ({rn}).wrapping_sub({op2});"));
                }
            }
            AluOp::Sbc => {
                self.line("let carry = cpu.c();");
                if data.set_flags {
                    self.line(format!(
                        "{destination} = cpu.sub_flags({rn}, {op2}, carry);"
                    ));
                } else {
                    self.line(format!(
                        "{destination} = ({rn}).wrapping_add(!({op2})).wrapping_add(carry as u32);"
                    ));
                }
            }
            AluOp::Rsb => {
                if data.set_flags {
                    self.line(format!("{destination} = cpu.sub_flags({op2}, {rn}, true);"));
                } else {
                    self.line(format!("{destination} = ({op2}).wrapping_sub({rn});"));
                }
            }
            AluOp::Rsc => {
                self.line("let carry = cpu.c();");
                if data.set_flags {
                    self.line(format!(
                        "{destination} = cpu.sub_flags({op2}, {rn}, carry);"
                    ));
                } else {
                    self.line(format!(
                        "{destination} = ({op2}).wrapping_add(!({rn})).wrapping_add(carry as u32);"
                    ));
                }
            }
            AluOp::Cmp => {
                self.line(format!("cpu.sub_flags({rn}, {op2}, true);"));
            }
            AluOp::Cmn => {
                self.line(format!("cpu.add_flags({rn}, {op2}, false);"));
            }
        }
    }

    fn compute_transfer_address(
        &mut self,
        at: &InstructionAt,
        mode: Mode,
        base_register: Reg,
        offset: &Operand2,
        add: bool,
        addressing: Addressing,
    ) -> (String, Option<String>) {
        let base = self.reg_expr(base_register, at, mode);
        let offset_expression = match offset {
            Operand2::Immediate(value) => format!("{value}u32"),
            Operand2::Register { .. } => {
                let (op2, _) = self.operand2(offset, at, mode, false);
                op2
            }
        };
        let sum = |left: &str, right: &str| {
            if add {
                format!("({left}).wrapping_add({right})")
            } else {
                format!("({left}).wrapping_sub({right})")
            }
        };
        match addressing {
            Addressing::Offset | Addressing::PreIndexed => {
                self.line(format!("let address = {};", sum(&base, &offset_expression)));
                let writeback =
                    (addressing == Addressing::PreIndexed).then(|| "address".to_owned());
                ("address".to_owned(), writeback)
            }
            Addressing::PostIndexed => {
                self.line(format!("let address = {base};"));
                ("address".to_owned(), Some(sum(&base, &offset_expression)))
            }
        }
    }

    /// Reads a cartridge word at a possibly-mirrored address.
    fn rom_word(&self, address: u32) -> Option<u32> {
        let normalized = normalize_rom_address(address)?;
        self.rom.read_u32(self.rom.offset_of(normalized)?)
    }

    fn rom_halfword(&self, address: u32) -> Option<u16> {
        let normalized = normalize_rom_address(address)?;
        self.rom.read_u16(self.rom.offset_of(normalized)?)
    }

    fn rom_byte(&self, address: u32) -> Option<u8> {
        let normalized = normalize_rom_address(address)?;
        self.rom
            .slice(self.rom.offset_of(normalized)?, 1)
            .map(|bytes| bytes[0])
    }

    fn folded_pc_relative(
        &self,
        at: &InstructionAt,
        mode: Mode,
        register: Reg,
        offset: &Operand2,
        add: bool,
        byte: bool,
    ) -> Option<u32> {
        if register != Reg::PC {
            return None;
        }
        let Operand2::Immediate(offset) = offset else {
            return None;
        };
        let base = pc_value(at.address, mode);
        let address = if add {
            base.wrapping_add(*offset)
        } else {
            base.wrapping_sub(*offset)
        };
        let word = self.rom_word(address)?;
        Some(if byte { word & 0xFF } else { word })
    }

    fn single_transfer(&mut self, at: &InstructionAt, mode: Mode, transfer: &SingleTransfer) {
        if transfer.load && transfer.rd == Reg::PC {
            self.emit_fault(at.address, "load into pc outside a terminator");
            return;
        }
        if transfer.load
            && self.options.fold_static_pools
            && transfer.addressing == Addressing::Offset
        {
            if let Some(value) = self.folded_pc_relative(
                at,
                mode,
                transfer.rn,
                &transfer.offset,
                transfer.add,
                transfer.byte,
            ) {
                self.folded += 1;
                self.line(format!(
                    "cpu.regs[{}] = {value:#010X}u32;",
                    transfer.rd.index()
                ));
                return;
            }
        }
        let (address, writeback) = self.compute_transfer_address(
            at,
            mode,
            transfer.rn,
            &transfer.offset,
            transfer.add,
            transfer.addressing,
        );
        if transfer.load {
            if transfer.byte {
                self.line(format!(
                    "cpu.regs[{}] = cpu.read8({address}) as u32;",
                    transfer.rd.index()
                ));
            } else {
                self.line(format!(
                    "cpu.regs[{}] = cpu.read32({address});",
                    transfer.rd.index()
                ));
            }
        } else if transfer.byte {
            self.line(format!(
                "cpu.write8({address}, cpu.regs[{}] as u8);",
                transfer.rd.index()
            ));
        } else {
            self.line(format!(
                "cpu.write32({address}, cpu.regs[{}]);",
                transfer.rd.index()
            ));
        }
        if let Some(writeback) = writeback {
            if transfer.rn != Reg::PC {
                self.line(format!("cpu.regs[{}] = {writeback};", transfer.rn.index()));
            }
        }
    }

    fn halfword_transfer(&mut self, at: &InstructionAt, mode: Mode, transfer: &HalfwordTransfer) {
        if transfer.load && transfer.rd == Reg::PC {
            self.emit_fault(at.address, "halfword load into pc");
            return;
        }
        let base = self.reg_expr(transfer.rn, at, mode);
        let offset = match transfer.offset {
            HalfwordOffset::Immediate(value) => format!("{value}u32"),
            HalfwordOffset::Register(register) => format!("cpu.regs[{}]", register.index()),
        };
        let sum = if transfer.add {
            format!("({base}).wrapping_add({offset})")
        } else {
            format!("({base}).wrapping_sub({offset})")
        };

        if transfer.load
            && self.options.fold_static_pools
            && transfer.rn == Reg::PC
            && transfer.addressing == Addressing::Offset
            && matches!(transfer.offset, HalfwordOffset::Immediate(_))
        {
            let offset = match transfer.offset {
                HalfwordOffset::Immediate(value) => u32::from(value),
                HalfwordOffset::Register(_) => 0,
            };
            let base = pc_value(at.address, mode);
            let address = if transfer.add {
                base.wrapping_add(offset)
            } else {
                base.wrapping_sub(offset)
            };
            let loaded = match transfer.kind {
                HalfwordKind::SignedByte => self.rom_byte(address).map(u32::from),
                _ => self.rom_halfword(address).map(u32::from),
            };
            if let Some(value) = loaded {
                let value = match transfer.kind {
                    HalfwordKind::UnsignedHalfword => value,
                    HalfwordKind::SignedHalfword => ((value as i16) as i32) as u32,
                    HalfwordKind::SignedByte => ((value as u8 as i8) as i32) as u32,
                };
                self.folded += 1;
                self.line(format!(
                    "cpu.regs[{}] = {value:#010X}u32;",
                    transfer.rd.index()
                ));
                return;
            }
        }

        let (address, writeback) = match transfer.addressing {
            Addressing::Offset | Addressing::PreIndexed => {
                self.line(format!("let address = {sum};"));
                let writeback =
                    (transfer.addressing == Addressing::PreIndexed).then(|| "address".to_owned());
                ("address".to_owned(), writeback)
            }
            Addressing::PostIndexed => {
                self.line(format!("let address = {base};"));
                ("address".to_owned(), Some(sum))
            }
        };

        if transfer.load {
            let load = match transfer.kind {
                HalfwordKind::UnsignedHalfword => {
                    format!("cpu.read16({address}) as u32")
                }
                HalfwordKind::SignedHalfword => {
                    format!("(cpu.read16({address}) as i16 as i32 as u32)")
                }
                HalfwordKind::SignedByte => {
                    format!("(cpu.read8({address}) as i8 as i32 as u32)")
                }
            };
            self.line(format!("cpu.regs[{}] = {load};", transfer.rd.index()));
        } else {
            self.line(format!(
                "cpu.write16({address}, cpu.regs[{}] as u16);",
                transfer.rd.index()
            ));
        }
        if let Some(writeback) = writeback {
            if transfer.rn != Reg::PC {
                self.line(format!("cpu.regs[{}] = {writeback};", transfer.rn.index()));
            }
        }
    }

    /// Emits a block transfer, optionally taking the loaded PC into `target`.
    fn block_transfer_body(
        &mut self,
        at: &InstructionAt,
        mode: Mode,
        transfer: &BlockTransfer,
        pc: PcLoad,
    ) -> bool {
        if transfer.registers == 0 {
            self.emit_fault(at.address, "block transfer with an empty register list");
            return false;
        }
        if transfer.load && transfer.registers & (1 << 15) != 0 {
            match pc {
                PcLoad::None => {
                    self.emit_fault(at.address, "block load into pc outside a terminator");
                    return false;
                }
                PcLoad::Discard | PcLoad::Target => {}
            }
        }
        let base = self.reg_expr(transfer.base, at, mode);
        self.line(format!("let base = {base};"));
        let count = transfer.registers.count_ones();
        let start = match transfer.mode {
            BlockMode::IncrementAfter => "base".to_owned(),
            BlockMode::IncrementBefore => "base.wrapping_add(4)".to_owned(),
            BlockMode::DecrementAfter => format!("base.wrapping_sub({}u32)", 4 * (count - 1)),
            BlockMode::DecrementBefore => format!("base.wrapping_sub({}u32)", 4 * count),
        };
        self.line(format!("let start = {start};"));

        let mut index = 0u32;
        for register in 0..16u8 {
            if transfer.registers & (1 << register) == 0 {
                continue;
            }
            let address = format!("start.wrapping_add({}u32)", 4 * index);
            if transfer.load {
                if register == 15 {
                    match pc {
                        PcLoad::Target => {
                            self.line(format!("let target = cpu.read32({address});"));
                        }
                        PcLoad::Discard | PcLoad::None => {}
                    }
                } else {
                    self.line(format!("cpu.regs[{register}] = cpu.read32({address});"));
                }
            } else {
                let value = self.reg_expr(Reg::from_bits(u32::from(register)), at, mode);
                self.line(format!("cpu.write32({address}, {value});"));
            }
            index += 1;
        }

        if transfer.write_back && transfer.base != Reg::PC {
            let writeback = match transfer.mode {
                BlockMode::IncrementAfter | BlockMode::IncrementBefore => {
                    format!("base.wrapping_add({}u32)", 4 * count)
                }
                BlockMode::DecrementAfter | BlockMode::DecrementBefore => {
                    format!("base.wrapping_sub({}u32)", 4 * count)
                }
            };
            self.line(format!(
                "cpu.regs[{}] = {writeback};",
                transfer.base.index()
            ));
        }
        true
    }

    fn multiply(&mut self, at: &InstructionAt, mode: Mode, multiply: &armerald_arm::Multiply) {
        if multiply.rd == Reg::PC {
            self.emit_fault(at.address, "multiply writes pc");
            return;
        }
        let rm = self.reg_expr(multiply.rm, at, mode);
        let rs = self.reg_expr(multiply.rs, at, mode);
        let accumulation = match multiply.accumulate {
            Some(accumulator) => {
                let value = self.reg_expr(accumulator, at, mode);
                format!(".wrapping_add({value})")
            }
            None => String::new(),
        };
        self.line(format!(
            "let result = ({rm}).wrapping_mul({rs}){accumulation};"
        ));
        if multiply.set_flags {
            self.line("cpu.set_multiply_flags(result);");
        }
        self.line(format!("cpu.regs[{}] = result;", multiply.rd.index()));
    }

    fn multiply_long(
        &mut self,
        at: &InstructionAt,
        mode: Mode,
        multiply: &armerald_arm::MultiplyLong,
    ) {
        if multiply.rd_lo == Reg::PC || multiply.rd_hi == Reg::PC {
            self.emit_fault(at.address, "long multiply writes pc");
            return;
        }
        let rs = self.reg_expr(multiply.rs, at, mode);
        let rm = self.reg_expr(multiply.rm, at, mode);
        if multiply.signed {
            self.line(format!(
                "let product = (({rm}) as i32 as i64).wrapping_mul(({rs}) as i32 as i64) as u64;"
            ));
        } else {
            self.line(format!(
                "let product = (({rm}) as u64).wrapping_mul(({rs}) as u64);"
            ));
        }
        if multiply.accumulate {
            self.line(format!(
                "let product = product.wrapping_add((((cpu.regs[{}] as u64) << 32) | \
                 cpu.regs[{}] as u64));",
                multiply.rd_hi.index(),
                multiply.rd_lo.index()
            ));
        }
        self.line(format!(
            "cpu.regs[{}] = product as u32;",
            multiply.rd_lo.index()
        ));
        self.line(format!(
            "cpu.regs[{}] = (product >> 32) as u32;",
            multiply.rd_hi.index()
        ));
        if multiply.set_flags {
            self.line("cpu.set_multiply_flags_64(product);");
        }
    }

    fn swap(&mut self, at: &InstructionAt, mode: Mode, byte: bool, rd: Reg, rm: Reg, rn: Reg) {
        if rd == Reg::PC || rm == Reg::PC || rn == Reg::PC {
            self.emit_fault(at.address, "swap with pc operand");
            return;
        }
        let address = self.reg_expr(rn, at, mode);
        let value = self.reg_expr(rm, at, mode);
        self.line(format!("let address = {address};"));
        if byte {
            self.line("let old = cpu.read8(address);");
            self.line(format!("cpu.write8(address, {value} as u8);"));
            self.line(format!("cpu.regs[{}] = old as u32;", rd.index()));
        } else {
            self.line("let old = cpu.read32(address);");
            self.line(format!("cpu.write32(address, {value});"));
            self.line(format!("cpu.regs[{}] = old;", rd.index()));
        }
    }

    /// Emits an expression that computes the destination of an indirect data-processing
    /// instruction, returning `false` when the operation cannot produce a target.
    fn data_value(
        &mut self,
        at: &InstructionAt,
        mode: Mode,
        data: &DataProcessing,
    ) -> Option<String> {
        let (op2, _) = self.operand2(&data.operand2, at, mode, false);
        let rn = self.reg_expr(data.rn, at, mode);
        Some(match data.op {
            AluOp::Mov => op2,
            AluOp::Mvn => format!("(!({op2}))"),
            AluOp::Add => format!("({rn}).wrapping_add({op2})"),
            AluOp::Sub => format!("({rn}).wrapping_sub({op2})"),
            AluOp::Rsb => format!("({op2}).wrapping_sub({rn})"),
            AluOp::And => format!("({rn}) & ({op2})"),
            AluOp::Orr => format!("({rn}) | ({op2})"),
            AluOp::Eor => format!("({rn}) ^ ({op2})"),
            AluOp::Bic => format!("({rn}) & (!({op2}))"),
            _ => return None,
        })
    }

    /// Loads the destination of an indirect branch into `target`.
    fn indirect_target(&mut self, last: &InstructionAt, mode: Mode) -> bool {
        match last.instruction.op {
            Op::BranchExchange { rm } => {
                if rm == Reg::PC {
                    self.emit_fault(last.address, "branch exchange through pc");
                    return false;
                }
                let value = self.reg_expr(rm, last, mode);
                self.line(format!("let target = {value};"));
                true
            }
            Op::DataProcessing(data) => {
                let Some(value) = self.data_value(last, mode, &data) else {
                    self.emit_fault(last.address, "indirect data-processing branch");
                    return false;
                };
                self.line(format!("let target = {value};"));
                true
            }
            Op::SingleTransfer(transfer) if transfer.load => {
                let (address, writeback) = self.compute_transfer_address(
                    last,
                    mode,
                    transfer.rn,
                    &transfer.offset,
                    transfer.add,
                    transfer.addressing,
                );
                self.line(format!("let target = cpu.read32({address});"));
                if let Some(writeback) = writeback {
                    if transfer.rn != Reg::PC {
                        self.line(format!("cpu.regs[{}] = {writeback};", transfer.rn.index()));
                    }
                }
                true
            }
            Op::HalfwordTransfer(transfer) if transfer.load => {
                let base = self.reg_expr(transfer.rn, last, mode);
                let offset = match transfer.offset {
                    HalfwordOffset::Immediate(value) => format!("{value}u32"),
                    HalfwordOffset::Register(register) => {
                        format!("cpu.regs[{}]", register.index())
                    }
                };
                let sum = if transfer.add {
                    format!("({base}).wrapping_add({offset})")
                } else {
                    format!("({base}).wrapping_sub({offset})")
                };
                let address = match transfer.addressing {
                    Addressing::Offset | Addressing::PreIndexed => {
                        self.line(format!("let address = {sum};"));
                        if let Some(writeback) = (transfer.addressing == Addressing::PreIndexed)
                            .then(|| "address".to_owned())
                        {
                            if transfer.rn != Reg::PC {
                                self.line(format!(
                                    "cpu.regs[{}] = {writeback};",
                                    transfer.rn.index()
                                ));
                            }
                        }
                        "address".to_owned()
                    }
                    Addressing::PostIndexed => {
                        self.line(format!("let address = {base};"));
                        if transfer.rn != Reg::PC {
                            self.line(format!("cpu.regs[{}] = {sum};", transfer.rn.index()));
                        }
                        "address".to_owned()
                    }
                };
                self.line(format!("let target = cpu.read16({address}) as u32;"));
                true
            }
            Op::BlockTransfer(transfer) => {
                self.block_transfer_body(last, mode, &transfer, PcLoad::Target)
            }
            _ => {
                self.emit_fault(
                    last.address,
                    "indirect branch through an unsupported instruction",
                );
                false
            }
        }
    }
}

/// Computes the register that indexes a jump table and expands its targets.
fn jump_table_info(block: &AnalyzedBlock) -> Option<(Reg, Vec<u32>)> {
    let targets: Vec<u32> = block
        .successors
        .iter()
        .filter(|successor| successor.kind == EdgeKind::JumpTable)
        .map(|successor| successor.address)
        .collect();
    let last = block.instructions.last()?;
    let index = match last.instruction.op {
        Op::DataProcessing(data) if data.rn == Reg::PC => match data.operand2 {
            Operand2::Register {
                rm,
                shift:
                    Some(Shift {
                        kind: ShiftKind::Lsl,
                        amount: ShiftAmount::Immediate(2),
                    }),
            } => rm,
            _ => return None,
        },
        Op::SingleTransfer(transfer) if transfer.rn == Reg::PC => match transfer.offset {
            Operand2::Register {
                rm,
                shift:
                    Some(Shift {
                        kind: ShiftKind::Lsl,
                        amount: ShiftAmount::Immediate(2),
                    }),
            } => rm,
            _ => return None,
        },
        _ => return None,
    };
    Some((index, targets))
}

/// Which shift-kind code the runtime's `shift` helper expects.
fn shift_kind_code(kind: ShiftKind) -> u8 {
    match kind {
        ShiftKind::Lsl => 0,
        ShiftKind::Lsr => 1,
        ShiftKind::Asr => 2,
        ShiftKind::Ror => 3,
        ShiftKind::Rrx => 4,
    }
}

/// Name of the static jump table of one block.
fn jump_table_name(block_address: u32) -> String {
    format!("JUMP_TABLE_{block_address:08X}")
}

/// Whether an instruction writes the program counter (used by tests).
#[allow(dead_code)]
fn writes_pc(instruction: &Instruction) -> bool {
    match instruction.op {
        Op::Branch { .. } | Op::BranchExchange { .. } => true,
        Op::DataProcessing(data) => data.rd == Reg::PC,
        Op::SingleTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::HalfwordTransfer(transfer) => transfer.load && transfer.rd == Reg::PC,
        Op::BlockTransfer(transfer) => transfer.load && transfer.registers & (1 << 15) != 0,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use armerald_arm::Mode;

    use super::{
        Instruction, InstructionAt, Op, Reg, pc_value, rust_name, shift_kind_code, writes_pc,
    };

    #[test]
    fn names_are_valid_rust_identifiers() {
        assert_eq!(rust_name("start"), "f_start");
        assert_eq!(rust_name("sub_08000204"), "f_sub_08000204");
        assert_eq!(rust_name("has space"), "f_has_space");
        assert_eq!(rust_name("8bad"), "f_8bad");
    }

    #[test]
    fn pc_value_respects_the_pipeline_offsets() {
        assert_eq!(pc_value(0x0800_0204, Mode::Arm), 0x0800_020C);
        assert_eq!(pc_value(0x0800_0204, Mode::Thumb), 0x0800_0208);
        assert_eq!(pc_value(0x0800_0206, Mode::Thumb), 0x0800_0208);
    }

    #[test]
    fn shift_codes_match_the_runtime() {
        assert_eq!(shift_kind_code(armerald_arm::ShiftKind::Lsl), 0);
        assert_eq!(shift_kind_code(armerald_arm::ShiftKind::Rrx), 4);
    }

    #[test]
    fn pc_writes_are_recognised() {
        let last = InstructionAt {
            address: 0x0800_0000,
            size: 4,
            instruction: armerald_arm::Instruction::always(Op::BranchExchange { rm: Reg::LR }),
        };
        assert!(writes_pc(&last.instruction));
        let instruction: Instruction =
            armerald_arm::Instruction::always(Op::BranchExchange { rm: Reg::R0 });
        assert!(writes_pc(&instruction));
    }
}
