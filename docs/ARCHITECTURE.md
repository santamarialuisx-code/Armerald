# Architecture

Armerald recompiles the ARM7TDMI code of *Pokémon Edición Esmeralda* (Spain) into native
Rust ahead of time. There is no CPU interpreter in the hot path: the cartridge's functions
become Rust functions, LLVM optimises them like any other Rust code, and a runtime crate
models the peripherals (screen, sound, timers, save, clock) that the game talks to.

This document describes the shape of the workspace: what each crate is responsible for,
how data flows from a `.gba` file to a native executable, the three problems the design is
built around, and the conventions the decoder follows so that later milestones can extend
it without breaking anything.

---

## 1. Crates and responsibilities

```text
                     ┌───────────────────┐
                     │   armerald-cli    │  `armerald` binary
                     └─────────┬─────────┘
             ┌───────────────┼──────────────────┐
             ▼               ▼                  ▼
   ┌─────────────────┐ ┌─────────────┐ ┌──────────────────┐
   │ armerald-core   │ │armerald-arm │ │ armerald-analyze │
   │ ROM, header     │ │decoder+text │ │ CFG, functions   │
   └─────────────────┘ └─────────────┘ └────────┬─────────┘
                                                ▼
                                       ┌──────────────────┐
                                       │ armerald-codegen │
                                       │ Rust emission    │
                                       └────────┬─────────┘
                                                ▼
                                       ┌──────────────────┐
                                       │   emerald-gen    │ build.rs → OUT_DIR
                                       └────────┬─────────┘
                                                ▼
                                       ┌──────────────────┐
                                       │ armerald-player  │ window, audio, input
                                       └────────┬─────────┘
                                                ▼
                                       ┌──────────────────┐      ┌───────────────┐
                                       │   armerald-rt    │─────►│ armerald-hw   │
                                       │ bus, PPU, IRQ…   │      │ map, registers│
                                       └──────────────────┘      └───────────────┘
```

| Crate | Responsibility | Milestone |
| --- | --- | --- |
| `armerald-core` | Loads the image, validates size/header/checksum, exposes SHA-1, header fields, cartridge↔offset mapping and the save-media detection by library signature. Knows nothing about hardware. | M1 (done) |
| `armerald-arm` | ARMv4T decoder (ARM + Thumb-1) producing a typed instruction tree, plus assembly text rendering. Knows nothing about memory. | M1 skeleton, M2 complete |
| `armerald-analyze` | Recursive-descent control-flow analysis, function discovery, jump tables, ARM/Thumb interworking, data-vs-code classification, coverage report, and the `symbols.toml` overlay. | M3 (done) |
| `armerald-codegen` | Emits Rust functions from the analyzed graph: basic blocks, direct calls, dispatch tables, literal-pool folding. | M4 (done) |
| `armerald-hw` | Dictionary of hardware facts: memory map and register addresses. No state, no `unsafe`. | M5 |
| `armerald-rt` | The machine itself: bus with wait states, DMA, timers, IRQ controller, BIOS HLE, CPU banks, PPU modes 0–5 and the frame API. | M4–M5 |
| `armerald-player` | Native frontend: `minifb` window, framebuffer presentation, keyboard input, worker-thread frame loop. `winit`/`cpal`/gamepad support arrives in M7. | M6–M7 |
| `emerald-gen` | The game crate. Its `build.rs` drives the recompiler and writes the generated module into `OUT_DIR`; the crate `include!`s it. | M4 (done) |
| `armerald-cli` | The `armerald` binary: `rom-info`, `disasm`, `analyze`, and later `emit`, `build`, `run`. | M1, M3 (done) |

The dependency arrows only point "downwards": no library crate ever depends on the CLI, and
`armerald-core`/`armerald-arm` depend on nothing but their own inputs. That keeps them
usable from `build.rs` (which must not pull in a binary's graph) and keeps test times short.

---

## 2. Data flow

```text
ROM → loader → decoder → analyzer → codegen → emerald-gen → armerald-player
```

1. **Load.** `armerald_core::Rom::load` reads the file, rejects wrong sizes, a bad header
   complement check or a first word that is not an ARM branch, then exposes the image as
   bytes plus decoded header fields and a SHA-1.
2. **Decode.** `armerald_arm::decode_arm`/`decode_thumb` turn four or two bytes at a given
   address into an `Instruction`. Branch targets are resolved to absolute addresses here,
   because the PC pipeline offset (`+8` / `+4`) is a property of the encoding, not of the
   analyzer.
3. **Analyze.** The analyzer walks from known roots (header branch, entry point, direct
   calls, interrupt vectors, stored callbacks, literal code pointers and referenced pointer
   tables) and builds basic blocks and a function list, recording every destination it
   could not resolve statically. §2.1 describes the pass in detail.
4. **Emit.** The code generator turns each function into Rust: one `fn` per detected
   function, `match`/`loop` per basic block, direct calls where the target is known, table
   dispatch elsewhere. §2.2 describes the emitted ABI and the fallback.
5. **Compile.** `emerald-gen`'s build script recompiles into `OUT_DIR/generated.rs` (cache
   keyed by code-generator version + ROM SHA-1 + options) and the crate compiles it as
   ordinary Rust. A checkout without a dump gets a placeholder module instead.
6. **Run.** `armerald-player` drives `armerald-rt`, which owns the frame loop, the PPU and
   every peripheral the game touches.

Everything in steps 2–4 is a pure function of the ROM bytes, so the pipeline is
reproducible and cacheable.

### 2.1 The analysis pass

`armerald analyze` is a single deterministic pass over the image:

* **Roots.** The ARM branch at `0x08000000` and the header entry point are seeded first.
  Direct `bl` targets become functions as they are found. The pass also recognises IRQ
  handlers written to `0x03007FFC`, constant `bx`/`ldr pc` tail calls, cartridge code
  pointers stored into writable RAM (callbacks and task functions), code pointers found in
  literal pools, and function-pointer tables (runs of code pointers) in data the discovered
  code references. The last three are heuristics, but an entry only becomes a function when
  it *decodes as a function*: unconditional first instruction, no reserved encoding, a
  plausible boundary before it, and a memory access or branch instead of an endless run of
  shifts.
* **Blocks.** Instructions are decoded at their address. A block ends at an unconditional
  or conditional branch, a return (`bx lr`, `pop {pc}`, `mov pc, lr`, `subs pc, lr, #4`),
  an unresolved indirect jump, an undefined encoding, a data boundary or the block bound.
  A branch that lands in the middle of an already decoded run **splits** that block, so the
  bytes are decoded once and the CFG still has a boundary to land on.
* **Constants.** Within a block, PC-relative literal loads, `adr`-style adds, immediate
  moves and simple ALU chains are tracked, which resolves `bx rN`, `mov pc, rN` and
  `ldr pc, [pc, #imm]` when the value is statically known. A literal's *value* is also
  inspected: a ROM address whose words form a run of code pointers is treated as a
  dispatcher, and a code pointer stored into RAM is treated as a callback installation.
  Pointer-table runs are validated as a whole: odd words force Thumb, even words may be
  either, and a run of case blocks that branch forward to a shared epilogue is accepted.
  This is what makes the split Thumb `mov pc, r0` tables (and their halfword-aligned case
  targets) land in the function list instead of being written off as data.
* **Classification.** Every byte is `code`, `data`, `suspect`, `copied-code` or
  unclassified. Literal-pool words, table words, constant cartridge reads, the header and
  zero padding are data; a reachable encoding that is not ARMv4T is suspect. ARM data
  words carry a random condition field, so code candidates are also required to be
  overwhelmingly unconditional.
* **Report.** `symbols.json` carries the function list, coverage buckets, per-bank
  distribution, unresolved destinations, copy sites and warnings; `coverage.md` is the
  human rendering. Every collection is sorted, so the output is byte-identical across runs.

### 2.2 The code generation pass

The emitter is a pure function of the analysis plus the ROM bytes, so the generated source is
reproducible and cacheable.

* **Function ABI.** `fn f_<name>(cpu: &mut Cpu) -> Result<(), Stop>`. All architectural state
  (registers, `cpsr`, the banked `sp`/`lr`/`spsr`, the bus) lives in `Cpu`; the generated
  function receives a mutable borrow and returns `Ok` for a normal return or `Err` for a stop
  (Halt, unresolved destination, budget, breakpoint, fault). The generator emits
  `advance(n)` at the top of every basic block: that accounts for `n` instructions, ticks the
  bus and timers, raises interrupt lines and takes a pending IRQ before the block runs.
* **Control flow.** Each function has a `'dispatch: loop { match cpu.pc { ... } }` with one
  arm per basic block. Fall-through sets `cpu.pc` and continues the loop; a direct call
  stores the return address in `r14` and calls the target function; a known tail call is
  `return f_target(cpu)`; a return is `return Ok(())`. A conditional terminator becomes an
  `if cpu.cond(code)` around the taken edge, with the fall-through below it.
* **Instructions.** Every ARMv4T operation lowers to Rust expressions over `cpu.regs`,
  `cpu.cpsr` and the flag helpers (`add_with_carry`, `sub_with_carry`, `shift`,
  `condition_holds`). Loads/stores go through `cpu.read*/write*`, which model unaligned
  rotation and the EWRAM/IWRAM mirrors. `mrs`/`msr` use the banked `spsr` helpers.
* **Static data.** A PC-relative `ldr` whose pool word is known becomes a constant
  assignment; the pool bytes themselves are never emitted as code. The two resolved jump
  tables become a bounds-checked `match` with one arm per entry.
* **Dispatch across blocks.** `DISPATCH_BLOCKS` maps all 37 880 block starts to their owner
  function. `dispatch(cpu, target, thumb)` normalises bit 0 (interworking), looks the block
  up, sets `cpu.pc` and calls the owner. `RETURN_ADDRESSES` holds every `bl` return site, so
  an interpreted `bx lr`/`pop {pc}` can resume a generated caller instead of being treated
  as an unknown destination. Anything else goes to the interpreter.
* **Interpreter fallback.** `Cpu::interpret` executes ARMv4T/Thumb-1 directly with its own
  call stack. It exists for three cases: RAM blobs copied at runtime, destinations the
  analyser could not resolve, and the IWRAM copy of the interrupt dispatcher. It returns
  `Return` or `Jump { address, thumb }`; the generated dispatcher then decides whether the
  jump lands in recompiled code, on a return address, or back in the interpreter. A jump is
  treated as a return when its destination matches the recorded return address, regardless of
  the instruction form (`bx lr`, `pop {r0}; bx r0`, `pop {pc}`, `ldr pc`), so compiled Thumb
  epilogues pop exactly one frame. PC loads interwork like the hardware: `bx`, `pop {pc}`,
  `ldr pc` and `ldm {pc}` select ARM or Thumb from bit 0 of the destination, while plain
  branches and `mov pc, rN` keep the current state; `CPSR.T` is updated with the interpreter's
  local mode so an interrupt saves the correct state. There is no per-call instruction cap: a
  fallback call can be the game's main loop, which legitimately never returns; callers bound a
  run with the instruction budget or the frame observer. Every entry and call is counted.
* **Machine bootstrap.** `armerald-rt` provides the bus (`crates/armerald-rt/src/bus.rs`),
  CPU and banks (`cpu.rs`), flag primitives (`flags.rs`), SWI HLE (`bios.rs`), the PPU
  (`ppu.rs`) and the exception entry/return used when an interrupt is taken. The bus owns the
  display clock: scanlines render at cycle 1006, HBlank/VBlank/VCount IRQs and DMA triggers are
  derived from it, `VCOUNT`/`DISPSTAT` reads are live, and `WAITCNT` wait states are charged per
  access. Taking an IRQ by calling the game's dispatcher directly bypasses the BIOS vector, so
  `Cpu::service_interrupts` saves and restores the interrupted `r0–r3`, `r12` and `lr` itself;
  the dispatcher runs in ARM mode and returns through `exception_return`. The BIOS SWIs are
  native Rust: decompression (LZ77/RL/Huffman), unfilters, BitUnPack,
  CpuSet/CpuFastSet, division, square root, arctangent and the affine helpers. Halt, Stop,
  IntrWait and VBlankIntrWait park the CPU and resume through the game's own handler.
* **Save media and RTC.** Flash 1 Mbit (`0x0E000000`) models the `FLASH1M_V103` command set,
  two 64 KiB banks selected with `0xB0`, byte programming, 4 KiB sector/chip erase and read-ID.
  `Bus::flash`/`load_flash` expose the raw 128 KiB image; `Runtime::save_to_path` writes an
  emulator-compatible `.sav`. The SII S-3511A clock sits on the cartridge GPIO port at
  `0x080000C4` (not `0x040000C4`, which is DMA1's count), with `CS`/`SCK`/`SIO` edge detection,
  command bytes MSB-first, data LSB-first and BCD date/time. It advances with emulated cycles
  from the configured seed, never with the host clock, so frame hashes stay deterministic.
* **Frames.** `Runtime::run_with` installs an observer that receives a `Frame` at the VBlank
  boundary (the framebuffer is complete and frozen there); `Runtime::run_frames` collects
  owned frames with a stable hash. Rendering is single-threaded, so the same input and image
  always produce the same frame hash. `armerald-player` keeps the game on one worker thread and
  sends owned frames to the `minifb` window, because suspending a generated Rust call stack at
  an arbitrary frame boundary (as `run_frames(entry, 1)` does) is not equivalent to continuing
  it; input reaches the runtime through an atomic sampled at the frame boundary.
* **Verification.** `crates/armerald-codegen/tests/emission.rs` checks lowering rules on
  synthetic images; `crates/emerald-gen/tests/boot.rs` runs the real dump from the entry
  point to the first VBlank-synchronised main-loop iteration and asserts that every executed
  block is in the generated table and that no destination was unresolved (see ROADMAP M4
  for the measured numbers).

---

## 3. The three problems the design is built around

### 3.1 Indirect jumps

Function tables and data-held pointers make the static call graph incomplete. Three layers,
in order of preference:

1. **Resolve statically.** Literal pools that contain pointers into the cartridge, jump
   tables addressed by `add pc, pc, rn, lsl #2` or `ldr pc, [pc, rn, lsl #2]`, stored
   callbacks and `bx` whose register is provably a constant are resolved during analysis
   (M3).
2. **Dispatch at runtime.** `dispatch(cpu, target, thumb)` normalises bit 0, looks the
   destination up in `DISPATCH_BLOCKS` (every basic block, so a destination may resume mid
   function) and calls the owner. A destination in `RETURN_ADDRESSES` resumes the generated
   caller that made the `bl`. This keeps unresolved pointers native whenever they land on
   code the analyzer did find.
3. **Interpret the remainder.** Destinations that are neither generated blocks nor generated
   return sites fall back to `Cpu::interpret`, a small ARMv4T/Thumb interpreter with its own
   call stack, banked registers and SWI HLE. Every entry and call is counted and logged so the
   holes can be closed one by one. It also runs code copied into RAM at runtime (the Flash
   library's stack routine, the IWRAM interrupt dispatcher). The fallback is a safety net,
   never the engine. The analyzer writes the worklist for this: every unresolved destination
   with its address, containing function, reason and disassembly.

### 3.2 Code copied into RAM

Routines copied to IWRAM/EWRAM do not exist as recompilable code at their final address.
The analyzer detects `CpuSet`/`CpuFastSet` calls whose source, destination and length are
constants in one block, records the copy (source, destination, length, site) and marks the
source range `copied-code` when it looks like a function. M4 does not recompile those blobs
into the generated module: the runtime copies them into the emulated RAM and the interpreter
executes them at their new address, counted like any other fallback. That is how the boot run
survives the Flash library's stack routine. The IWRAM copy of the interrupt dispatcher has
the same treatment. Dynamic copies (DMA, loops) are not detected statically and stay in the
unresolved list; recompiling RAM blobs at their destination is M6 work. This is also the path
that keeps the interpreter in control of the game's main loop after the Flash routine's tail
jump (see ROADMAP M5, known M6 work).

### 3.3 Data mistaken for code

Recursive descent happily disassembles literal pools. Mitigations in place: only reachable
destinations are followed, instruction sequences are validated before a speculative root
becomes a function, a reachable run that does not decode is stopped and reported, ARM
pointer tables are rejected by requiring an unconditional first instruction, long runs with
no memory access or branch are demoted to suspect, and the coverage report lists suspect
regions instead of generating code for them.

---

## 4. ARM7TDMI realities the design respects

These are properties of the CPU in the cartridge, not of our code, and every layer above
depends on them being modelled correctly:

| Reality | Consequence for the design |
| --- | --- |
| **ARMv4T only**: ARM (32-bit) plus Thumb-1 (16-bit). No Thumb-2, no `clz`, no immediate `blx`, no SIMD; `blx` exists only in register form on ARMv5 and not at all here. | The decoder covers exactly ARMv4T. ARMv5+/reserved encodings become `Op::Undefined` so the analyzer can treat them as data instead of generating wrong code. |
| **Pipeline semantics**: while code reads `r15`, it sees the current instruction address `+8` in ARM and `+4` in Thumb. | Branch and literal-pool targets are resolved at decode time, where the instruction's own address is known. Nothing downstream re-does that arithmetic, which removes an entire class of off-by-one bugs. |
| **Conditional execution** on every ARM instruction (4-bit condition field); in Thumb only `b<cond>`. | `Instruction { condition, op }` keeps the condition out of every `Op` variant, so codegen cannot forget it. `Nv` is preserved instead of being folded into `Al`. |
| **`ldm`/`stm`** with register lists and the four addressing modes; `ldrd`/`strd` do not exist. | `BlockTransfer` carries `mode`, `write_back`, `registers` and the `^` flag; `ldrd`/`strd` are rejected as undefined rather than decoded as `ldrsb`/`ldrsh`. |
| **CPU modes**: recompilation does not need `usr`/`svc`/`irq`/`fiq` as real states, but it **does** need the register banks if the game uses `msr`/`mrs` and the IRQ vector. | The entry code already writes `cpsr` and switches modes before touching any game function (`docs/ROM.md` §3), so the runtime must model the banked stack pointers from the first instruction, not as a later refinement. |

## 5. Decoder conventions (phase 1 baseline)

These choices are load-bearing for M2/M3 snapshots, so they are written down here.

* **`Instruction` = condition + operation.** `Instruction { condition, op }` keeps the ARM
  condition out of every `Op` variant. Condition `0b1111` decodes to `Condition::Nv` and is
  *not* folded into `Al`: it is architecturally undefined on ARMv4T and must stay visible.
* **Branch targets are absolute.** `Op::Branch { target }` is computed from the instruction
  address at decode time. The analyzer never re-does pipeline arithmetic.
* **Thumb shifts are canonicalised.** Thumb `lsls r0, r1, #2` decodes to
  «move with a shifted operand» and renders as `movs r0, r1, lsl #2`. Semantically
  identical, unambiguous, and it keeps one representation for both instruction sets.
* **`push`/`pop` are rendered as such.** `stmdb sp!, {...}` and `ldmia sp!, {...}` print as
  `push`/`pop`; other block transfers keep their formal mnemonic (`stmia`, `ldmib`, …).
* **Register lists are expanded.** `{r4, r5, lr}` rather than `{r4-r5, lr}`.
* **Immediates**: `#0`…`#9` in decimal, `#0x10` and above in hexadecimal. Shift amounts are
  always decimal (`lsl #16`).
* **Nothing is guessed.** An encoding that is not a legal ARMv4T instruction — reserved
  patterns, and everything ARMv5 or later added (`blx`, `clz`, `ldrd`/`strd`, `rev`, `bkpt`,
  …) — decodes to `Op::Undefined { raw }` with the raw bits preserved, and the disassembler
  prints `(undefined 0x…)`. A wrong instruction is worse than a visible gap: the analyzer
  uses "this range is not code" as a data-vs-code signal.
* **Coprocessor encodings are decoded.** The ARM7TDMI exposes the coprocessor interface even
  though the GBA wires nothing to it, so `cdp`, `mcr`/`mrc` and `ldc`/`stc` are represented
  rather than treated as data.
* **Golden snapshots are plain text.** `crates/armerald-arm/tests/snapshots/*.txt` are
  compared by the test itself; the available snapshot crates depend on `tempfile`, which
  brings back `windows-sys` and the `dlltool` requirement described in §6.

---

## 6. Dependencies and toolchain policy

* Rust **stable**, `edition = "2024"`, MSRV **1.85** (declared in all manifests).
* Every external dependency is pinned to an **exact** version (`=x.y.z`) in the workspace
  manifest; crates inherit them with `workspace = true`.
* `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings` gate every commit; CI
  runs them on Linux and Windows.
* Errors: `thiserror` in libraries, `anyhow` only in the CLI. `unwrap()`/`expect()` are
  confined to tests and build scripts.
* `#![forbid(unsafe_code)]` in every crate except `armerald-rt` (and `armerald-hw` if it
  ever needs it); there, every block carries a `// SAFETY:` justification.

### Why colour output is disabled

`clap`'s `color`/`wrap_help` features and `tracing-subscriber`'s `ansi` feature pull in
`anstream`/`anstyle-wincon`/`nu-ansi-term`, which depend on `windows-sys`. On a windows-gnu
toolchain that dependency makes the build require `dlltool`, a native import-library
generator that a plain rustup install does not provide. Dropping those features keeps the
project buildable with nothing but rustup on every three platforms, and `rom-info --json`
already provides machine-readable output.

### Dependencies reserved for later milestones

Pinned now so the versions are decided once; they are *not* declared in the manifest until a
crate actually uses them (Cargo warns about unused workspace dependencies):

| Crate | Version | Needed by |
| --- | --- | --- |
| `bitflags` | `=2.13.2` | M5, typed I/O registers |
| `bytemuck` | `=1.25.2` | M5, framebuffer transfer |
| `winit` | `=0.30.13` | M5, window and input |
| `pixels` | `=0.17.2` | M5, framebuffer presentation |
| `cpal` | `=0.18.2` | M7, audio output |
| `gilrs` | `=0.11.2` | M7, gamepad input |

`symbols.toml` turned out not to need the `toml` crate: the overlay is a small, documented
subset (four tables of string pairs), and a purpose-built parser gives the line-addressed
diagnostics the format needs without a dependency.

---

## 7. Repository layout rules

* `rom/` is where the cartridge image belongs. It is git-ignored except for `.gitkeep`, and
  the image is never copied, moved or committed by tooling.
* `gen/` holds intermediate recompiler output and is git-ignored.
* `symbols.toml` (versioned) is the editable overlay that gives generated names
  (`sub_08000204`) human names. See the file for the format.
* `docs/` is the source of truth: `ROM.md` for the dump, `HARDWARE.md` for the machine,
  `TESTING.md` for how the layers are validated, `ROADMAP.md` for milestones, `LEGAL.md` for
  scope.
* `test-roms/` holds public CPU test ROMs you download yourself. It is git-ignored for the
  same reason the cartridge is: they are not ours to redistribute.
