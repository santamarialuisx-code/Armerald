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
| `armerald-codegen` | Emits Rust functions from the analyzed graph: basic blocks, direct calls, dispatch tables, literal-pool folding. | M4 |
| `armerald-hw` | Dictionary of hardware facts: memory map and register addresses. No state, no `unsafe`. | M5 |
| `armerald-rt` | The machine itself: bus with wait states, PPU, APU, DMA, timers, IRQ controller, BIOS HLE, Flash 1 MiB save, SII real-time clock. | M5 |
| `armerald-player` | Native frontend: `winit` window, framebuffer presentation, `cpal` audio, gamepad/keyboard input, frame loop, save states. | M5–M7 |
| `emerald-gen` | The game crate. Its `build.rs` drives the recompiler and writes the generated module into `OUT_DIR`; the crate `include!`s it. | M4 |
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
   dispatch elsewhere.
5. **Compile.** `emerald-gen`'s build script recompiles into `OUT_DIR/generated.rs` (cache
   keyed by ROM SHA-1) and the crate compiles it as ordinary Rust.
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
* **Classification.** Every byte is `code`, `data`, `suspect`, `copied-code` or
  unclassified. Literal-pool words, table words, constant cartridge reads, the header and
  zero padding are data; a reachable encoding that is not ARMv4T is suspect. ARM data
  words carry a random condition field, so code candidates are also required to be
  overwhelmingly unconditional.
* **Report.** `symbols.json` carries the function list, coverage buckets, per-bank
  distribution, unresolved destinations, copy sites and warnings; `coverage.md` is the
  human rendering. Every collection is sorted, so the output is byte-identical across runs.

---

## 3. The three problems the design is built around

### 3.1 Indirect jumps

Function tables and data-held pointers make the static call graph incomplete. Three layers,
in order of preference:

1. **Resolve statically.** Literal pools that contain pointers into the cartridge, jump
   tables addressed by `add pc, pc, rn, lsl #2` or `ldr pc, [pc, rn, lsl #2]`, stored
   callbacks and `bx` whose register is provably a constant are resolved during analysis
   (M3).
2. **Dispatch at runtime.** A generated dispatcher checks that an indirect destination
   belongs to a recompiled function and jumps there, so an unresolved pointer stays native.
3. **Interpret the remainder.** Only destinations that are neither resolved nor in the
   recompiled set fall back to a small interpreter, with a counter and a log entry per
   address so the holes can be closed one by one. The fallback is a safety net, never the
   engine. The analyzer writes the worklist for this: every unresolved destination with its
   address, containing function, reason and disassembly.

### 3.2 Code copied into RAM

Routines copied to IWRAM/EWRAM do not exist as recompilable code at their final address.
The analyzer detects `CpuSet`/`CpuFastSet` calls whose source, destination and length are
constants in one block, records the copy (source, destination, length, site) and marks the
source range `copied-code` when it looks like a function. Recovery and recompilation of the
blob at its destination, or an explicit "interpreted" marker for dynamic copies, is
code-generation work (M4). Dynamic copies (DMA, loops) are not detected statically and stay
in the unresolved list.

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
