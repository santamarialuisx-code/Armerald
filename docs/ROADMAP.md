# Roadmap

Milestones M0–M7 from the project brief, with the command that proves each one. A milestone
is only marked done when its criteria were actually executed and their output recorded — in
the commit message or in this document.

Status legend: **done**, **partial** (skeleton in place), **planned**.

---

## M0 — Scaffold · **done**

Workspace with all nine crates, pinned dependencies, toolchain file, licenses, CI.

```powershell
cargo build --workspace
cargo test --workspace
cargo clippy --all-targets --workspace -- -D warnings
cargo fmt --all -- --check
```

## M1 — Loader + `rom-info` + basic disassembly · **done**

* `armerald-core`: validated loader (`Rom::load`), header decoding, SHA-1, cartridge↔offset
  mapping, save-media detection by library signature. Unit tests use a synthetic 16 MiB
  fixture, never the real image.
* `armerald-arm`: instruction model, ARM and Thumb-1 decoders for the common encodings,
  text rendering, 28 unit tests.
* `armerald-cli`: `rom-info` (table and `--json`) and `disasm` (ARM/Thumb, odd Thumb
  addresses normalised).
* Documentation set and CI.

```powershell
cargo run -p armerald-cli -- rom-info "rom/Pokemon - Edicion Esmeralda (Spain).gba"
cargo run -p armerald-cli -- disasm "rom/Pokemon - Edicion Esmeralda (Spain).gba" --mode arm --addr 0x08000204 --count 8
```

Expected (real output, abbreviated):

```text
SHA-1            fe1558a3dcb0360ab558969e09b690888b846dd9
Title            "POKEMON EMER"
Game code        "BPES"
Header checksum  0x64 (valid)
Entry point      0x08000204
Save media       Flash 1 Mbit (128 KiB) — FLASH1M_V103 at 0x089A5674
Real-time clock  SIIRTC_V001 at 0x089A579C
```

```text
08000204  e3a00012  mov r0, #0x12
08000208  e129f000  msr cpsr_fc, r0
0800020C  e59fd028  ldr sp, [pc, #0x28]
```

## M2 — Complete ARMv4 / Thumb-1 decoder · **done**

Every ARM7TDMI instruction class, no panics on arbitrary input, deterministic text.

* ARM: data processing (register/immediate/shifted/immediate-rotated), branches, `bx`,
  single/halfword/block transfers, `mul`/`mla`, `umull`/`umlal`/`smull`/`smlal`,
  `swp`/`swpb`, `mrs`/`msr` (register and immediate), `swi`, and `cdp`/`mcr`/`mrc`/`ldc`/`stc`.
* Thumb-1: shifts, add/subtract, `mov`/`cmp`/`add`/`sub` immediate, all sixteen ALU ops,
  high-register operations, `bx`, both load/store families, `ldrh`/`strh`, PC/SP-relative
  address generation, `add`/`sub sp`, `sxth`/`sxtb`/`uxth`/`uxtb`, `push`/`pop`,
  `ldmia`/`stmia`, conditional and unconditional branches, the `bl` pair, `swi`.
* Encodings that are **not** ARMv4T — `blx` (both forms), `clz`, `ldrd`/`strd`, `rev`/`rev16`/
  `revsh`, `bkpt`, the ARMv3 reserved `cmp`-without-`S` space, `mcrr`/`mrrc`, `setend`-class
  patterns — decode to `Op::Undefined` with the raw bits kept. Nothing is ever decoded as a
  wrong instruction.
* Golden snapshots (plain text, see `docs/TESTING.md`) over hand-encoded blocks covering
  every class, plus a deterministic "arbitrary data" block.
* Real-image harness: the first 64 KiB of the user's dump is walked in both states, and the
  documented entry point is asserted against `docs/ROM.md`.
* Public test ROM harness (`test-roms/`, git-ignored) ready for *gba-tests*, *ARMWrestler*
  and the *mGBA suite*; it skips with a note when the directory is absent.

Acceptance — measured, not claimed:

```text
cargo test -p armerald-arm --test real_images -- --nocapture   (ARMERALD_ROM set)
arm:   16384 instructions decoded over the first 64 KiB, 1909 undefined (11.7%)
thumb: 31582 instructions decoded over the first 64 KiB,  190 undefined (0.6%)
```

No panic anywhere, and the entry-point test reproduces the eight instructions in
`docs/ROM.md`. The non-zero undefined share is data (literal pools, packed graphics, strings)
being decoded as instructions by design — classifying it is M3's job.

## M3 — Static analysis · **done**

Recursive descent from known roots, jump tables, interworking, data-vs-code.

* `armerald-analyze` builds basic blocks and a function list from the header branch, the
  header entry point, every direct `bl`, IRQ handlers written to `0x03007FFC`, resolved
  constant `bx`/`ldr pc` tail calls, code pointers stored into writable RAM, literal-pool
  code pointers and function-pointer tables found in data the discovered code references.
  Every speculative entry is validated before it is explored, and a branch that lands
  inside an already decoded run splits the block instead of duplicating instructions.
* A constant tracker resolves `bx`, `mov pc` and `ldr pc` when the destination comes from a
  literal, an `adr`, a ROM table or a short ALU chain; unresolved destinations are recorded
  with their instruction.
* Jump tables: `add pc, pc, rN, lsl #2` (a table of branch instructions) and
  `ldr pc, [pc, rN, lsl #2]` (a table of absolute pointers). ARM/Thumb switching follows bit
  0 of `bx` targets; `ldr pc`/`mov pc` do not switch state, because the ARM7TDMI does not
  either.
* Data-vs-code: literal pools, table words, constant cartridge reads and zero padding are
  data; a reachable encoding that is not ARMv4T is suspect. Nothing is guessed: pointer
  tables decode as condition-`EQ` words and are rejected by requiring an unconditional
  first instruction, a plausible function boundary and a memory access or branch.
* `symbols.toml` overlay: function names, data labels and comments, with line-addressed
  parse errors, Rust-identifier validation, collision detection, and warnings for addresses
  the analysis did not discover.
* Coverage report: byte totals per class, a per-64-KiB-bank breakdown, the complete
  unresolved-destination list, detected code copies, warnings, and a method/limits section.

Acceptance — measured on the real dump, `gen/` output is git-ignored:

```text
cargo run -p armerald-cli -- analyze "rom/Pokemon - Edicion Esmeralda (Spain).gba"
rom          POKEMON EMER (BPES, 16 MiB, sha1 fe1558a3dcb0360ab558969e09b690888b846dd9)
functions    8 083 (20 ARM, 8 063 Thumb)
instructions 264 638
coverage     code 569 253 B (3.39 %) · data 91 161 B (0.54 %) · copied 0 B · suspect 2 B · unknown 16 116 800 B
unresolved   8 293 destinations
symbols      overlay 'symbols.toml' applied
wrote        gen/symbols.json
             gen/coverage.md
```

`symbols.json` is 4.4 MiB and `coverage.md` 785 KiB for this image. Both are deterministic:
the same image and options produce byte-identical files. The code share is small because
the cartridge is mostly compressed graphics, audio and map data; those bytes stay in the
unclassified bucket instead of being claimed as code. The unresolved list is the
dispatcher/interpreter worklist: it contains dynamic callback sites (function pointers loaded
from RAM) as well as genuinely unknown destinations, so it is not a count of interpreted
instructions. `armerald analyze --no-pointer-tables --no-literal-pointers` runs the
conservative variant (direct roots only) for comparison.

The numbers above are from the current analyser. At M3 the same command reported 4 526
functions, 156 629 instructions, 336 302 B of code and 5 264 unresolved destinations; the
split-table work in M4 discovers roughly twice as many functions and code because it now
expands the Thumb `mov pc` dispatchers the M3 heuristic rejected.

## M4 — Code generation · **done**

One native Rust function per analysed function, plus the machine the game actually needs to
reach its first frame.

* **ABI.** Every recompiled function is `fn f_name(cpu: &mut Cpu) -> Result<(), Stop>`.
  Registers live in `Cpu`; a block first calls `cpu.advance(n)` to account for its
  instructions, bus traffic and interrupts, then executes the lowered instructions. A
  function ends with `return Ok(())` (a return) or a direct tail call.
* **Blocks and dispatch.** Every basic block is a `match cpu.pc` arm inside its function's
  `'dispatch: loop`. A single generated table (`DISPATCH_BLOCKS`, 37 880 entries) maps every
  block address to its owner function, so a computed destination can resume at any block
  boundary, not only at a function entry. `RETURN_ADDRESSES` records every `bl` return site so
  a computed `bx lr`/`pop {pc}` from the interpreter can resume the generated caller.
* **Calls and tail calls.** Known `bl` targets become native calls; the ARM `bl` writes the
  even return address, the Thumb `bl` writes `return | 1` (the epilogues use `bx rN`).
  Known tail calls become `return f_target(cpu)`. Unresolved destinations go through
  `dispatch(cpu, target, thumb)`.
* **Literal pools.** PC-relative loads whose pool word is static are folded to a literal
  assignment (18 675 loads on this image); `--no-fold-pools` disables it.
* **Jump tables.** The two idioms the analyser resolves (`add pc` branch tables and
  `ldr pc` pointer tables) are emitted as bounds-checked Rust `match` on the table index,
  with one arm per valid entry.
* **Interpreter fallback.** Destinations that are neither recompiled nor resolvable are
  interpreted (ARMv4T + Thumb-1, banked SP/LR/SPSR, BIOS SWIs) and counted
  (`Stats::interpreted`, `Stats::interpreter_calls`); `--deny-interpreter-fallback` turns a
  fallback into an error for CI. This is what runs the Flash library's stack-copied Thumb
  routine and the IWRAM copy of the interrupt dispatcher.
* **Bootstrap machine.** `armerald-rt` grew the memory bus (ROM/EWRAM/IWRAM/VRAM/palette/OAM/
  I/O, mirrors, unaligned rotation, DMA, timers, VBlank/HBlank/VCount/IRQ lines), the CPU
  register bank and flags helpers, SWI HLE (RegisterRamReset, Halt/IntrWait, Div, Sqrt,
  ArcTan, CpuSet/CpuFastSet, affine, BitUnPack, LZ77/RL/Huffman, Diff filters, sound
  stubs) and the exception entry/return used by the game's IRQ handler. PPU/APU/save are
  still M5.
* **Pipeline.** `emerald-gen/build.rs` loads the ROM given by `ARMERALD_ROM` (or
  `rom/…`), analyses it, applies `symbols.toml`, generates the module and writes it to
  `OUT_DIR/generated.rs`. It caches by `CODEGEN_VERSION` + ROM SHA-1 + options; a missing ROM
  produces a placeholder module so the workspace still builds. `armerald emit` writes the
  same source to `gen/generated.rs` for inspection.

Acceptance — measured on the real dump (SHA-1 `fe1558a3…46dd9`):

```text
cargo check -p emerald-gen                                  # generated module, ~44 MB source
cargo test -p emerald-gen --test boot -- --nocapture
recompiled module  8 083 functions · 37 880 blocks · 264 638 instructions · 18 675 folded loads
stop               breakpoint at 0x080008AC (WaitForVBlank, second entry)
run                903 035 block entries · 2 942 288 instructions
                   46 BIOS calls · 24 interrupts · 210 080 interpreted instructions (27 fallbacks)
trace              360 unique blocks, all in the recompiled table
                   0 unresolved destinations · 0 faults
```

These numbers are re-measured on the M5 runtime: wait states and the interpreter's frame
handling changed the trace (the original M4 run was 221 771 block entries, 1 335 882
instructions, 8 interrupts and 653 089 interpreted instructions). The split-table analyser
added 3 556 functions and 108 005 instructions to the module, but the executed boot path is
the same block set.

**Deviation from the planned criterion.** The plan stopped at the first BIOS `Halt`. This
image contains exactly one Halt-class SWI in the whole analysed image, in a non-boot routine:
the startup path and main loop synchronise by polling a VBlank flag. The acceptance is
therefore the first *completed* VBlank-synchronised main-loop iteration (the second entry into
`WaitForVBlank`, after one interrupt was taken and serviced through the game's own handler),
with the trace and zero faults/unresolved destinations proving no desynchronisation. The
interpreter fallback is exercised by the Flash library's copied routine and by the IWRAM
interrupt dispatcher, both of which run during boot.

Known limits at the end of M4: IRQ timing was block-granular (closed by the M5 per-scanline
PPU), the BIOS HLE is cross-checked against GBATEK/mGBA for the single-buffer formats this
path uses but does not cover the read-by-callback variants (still open), and the split
`ldr r0,=table; …; mov pc,r0` site is a dynamic dispatch by nature — its targets are now
discovered and native, but the site itself cannot be resolved to one target without the
runtime index. Code copied to RAM is still interpreted at its destination; recompiling those
blobs is M6 work and is also what keeps the interpreter in control after this boot milestone.


## M5 — Hardware runtime · **done**

The machine the recompiled code runs on: display, interrupts, DMA, timers, wait states and the
BIOS wait calls, with a deterministic frame API.

* **PPU (`armerald-rt/src/ppu.rs`).** Modes 0–5; text backgrounds (16/256 colours, scroll,
  flips, all four screen sizes) and affine backgrounds (19.8 reference points, wrap, mosaic);
  bitmap modes 3/4/5 including the BG2 affine transform; 128 OBJ sprites in normal, affine,
  semi-transparent and OBJ-window modes with 1D/2D tile mapping; WIN0/WIN1/OBJ windows with the
  documented priority and WININ/WINOUT split; alpha and brightness blending; screen-anchored
  mosaic; forced blank displays white. Scanlines are rendered at cycle 1006 of their line, so
  HBlank/VCount handler changes take effect on the next line, and the framebuffer is complete
  and frozen when VBlank starts.
* **Display timing.** 1232 cycles per line, 228 lines; HBlank IRQ on every line including
  VBlank, HBlank DMA only on visible lines; VBlank flag on lines 160–226 and the VBlank IRQ at
  line 160; `LYC` matched edge-triggered, including immediate re-evaluation when `DISPSTAT` is
  written. `VCOUNT`/`DISPSTAT` reads are generated from the live timing.
* **DMA.** Four channels with immediate/VBlank/HBlank/special start timing, repeat and
  reload semantics, 16/32-bit units and address stepping, end-of-transfer IRQ. VBlank DMA runs
  at the VBlank event before the handler; HBlank DMA runs at cycle 1006 of visible lines.
* **Timers.** Prescalers, reload-on-overflow, 0→1 enable reload, cascade between timers and
  overflow IRQs. **Bus wait states** from `WAITCNT` are charged per data access.
* **BIOS HLE.** `Halt`/`Stop`/`IntrWait`/`VBlankIntrWait` now park the CPU and resume through
  the game's own interrupt handler instead of stopping the run; `SoftReset` unwinds as a
  restart request. The **`CpuSet`/`CpuFastSet` control bits were corrected** (bit 26 selects
  32-bit units, bit 24 selects a fixed source), which fixes the sound driver's IWRAM copy.
* **Frame API.** `Runtime::run_with` hands each completed `Frame` to an observer;
  `Runtime::run_frames` returns owned frames with a stable FNV-1a hash. The interpreter
  fallback now delivers frames and respects the instruction budget.
* **Interpreter coverage fixes.** Generated code installs `is_recompiled`/`is_return_address`
  checks, `bx` return sites are recorded, and an interpreted `bx lr` back into interpreted code
  continues in the same context instead of restarting the interpreter (which used to recurse
  on the IWRAM IRQ dispatcher). The interrupt dispatcher's `bx`-to-handler and its return are
  covered by unit-level hardware tests only insofar as the real cartridge exercises them.

Acceptance — measured on the real dump (SHA-1 `fe1558a3…46dd9`):

```text
cargo test -p emerald-gen --test m5_frame -- --nocapture
first real frame: index 16, hash 6b7af8a983381260, 5 distinct colours,
                  dominant 0x6F7B, 1334 non-dominant pixels
second fresh run: same index, same hash, same palette (determinism)
frame dumped to gen/frames/first_real_frame.ppm (git-ignored) and inspected visually:
the cartridge's copyright screen (grey field, light text glyphs)
```

The M4 boot acceptance still passes on the M5 runtime; its trace numbers changed because the
bus now charges wait states and the interpreter services frames:

```text
cargo test -p emerald-gen --test boot -- --nocapture
stop: breakpoint at 0x080008AC after 903 035 blocks / 2 942 288 instructions
      (indirect 6, swis 46, interrupts 24, interpreted 210 080)
0 faults, 0 unresolved destinations
```

Known M6 follow-up (addressed by the M6 continuous-run work): the Flash save library's
interpreted path still runs the main loop inside the fallback. It used to leak one call frame
for every Thumb `pop {r0}; bx r0` epilogue and cap a fallback call at 4M instructions, so a
long session aborted after a few seconds. Any control transfer to the recorded return address
now pops the interpreter's call stack, the per-call cap is gone, and a bounded run is controlled
by the instruction budget or the frame observer. The main loop still runs interpreted; promoting
it to recompiled code is a performance task, not a correctness one.

## M6 — Playable · **in progress**

Title screen → intro → new game → Littleroot Town → first battle. Flash 1 Mbit save with the
SII clock emulated and a portable `.sav`.

Acceptance: a ten-minute session without a crash, save and reload.

Progress:

* **Continuous execution unblocked.** `crates/emerald-gen/tests/m6_continuous.rs` streams
  frames instead of collecting them: 600 frames by default (130 s in a debug build, last hash
  `7fc65d7ed479e813`, 22 colours) and 10 000 frames behind `--ignored` (1 983 s, last hash
  `b6ac157dd502ed10`, 20 colours). Both run without a fault.
* **Input.** `KEYINPUT`/`KEYCNT` are modelled (active-low register, `KEYCNT` IRQ enable and
  AND/OR mode), and the runtime exposes an active-high keypad API. `tests/m6_input.rs` boots
  the real image, streams 200 idle frames, presses Start for 8 frames and then 180 more: all
  three chunks complete without a fault, the frame hash changes, and the screen grows from 19
  to 30 colours as the title/intro sequence plays.
* **Interworking and IRQ fixes.** The interpreter now switches ARM/Thumb on every PC load
  (`pop {pc}`, `ldr pc`, `ldm {pc}`), not only on `bx`, and keeps `CPSR.T` in sync with its
  local mode. The runtime also preserves the interrupted `r0–r3`, `r12` and `lr` around the
  game's IRQ dispatcher, as the BIOS vector does. Without these, the sound engine returned to
  Thumb callers in ARM state and executed a literal pool as code.
* **Player.** `armerald-player` runs the cartridge in a worker thread and exchanges frames and
  key state with a `minifb` window, so the native call stack is never suspended mid-frame.
* **Flash and RTC.** Flash 1 Mbit uses the `FLASH1M_V103` command set: read-ID, bank select,
  byte program, 4 KiB sector erase and chip erase, with a dirty flag and raw 128 KiB
  `.sav` load/store (64 KiB images are mirrored into both banks). The erase path accepts the
  driver's second unlock sequence (`AA`/`55` after `80`), which the game emits before `30` or
  `10`. The SII S-3511A clock is bit-banged on the cartridge GPIO port at `0x080000C4` (not
  the CPU I/O block): command bytes MSB-first, data LSB-first, BCD
  year/month/day/weekday/hour/minute/second, status `0x40` (24-hour mode), 3-wire
  `CS`/`SCK`/`SIO` timing. It advances with emulated cycles from
  `RuntimeConfig::rtc_seed_unix`, so runs stay deterministic. `tests/m6_save_rtc.rs` boots the
  real image with a configured save, runs 200 frames, checks that the clock advanced, flushes
  the image and reloads it byte-for-byte.
* Next: the ten-minute save/reload acceptance and the route to the first battle.

## M7 — Polish · **planned**

MP2K audio through the FIFOs with correct timing, gamepad support, scaling/filters, save
states, profiling to 60 fps with margin, cross-platform packaging.

---

## Validation strategy

1. **Unit and snapshot tests.** Every decoder class has table-driven tests written by hand
   from the encoding diagrams; the committed snapshots in
   `crates/armerald-arm/tests/snapshots/` guard against regressions in text output.
2. **Public CPU test ROMs** (not versioned, see `docs/TESTING.md`): the standard ARM/Thumb
   exercise suites. At M2 they exercise the decoder; from M5 they are executed and their
   pass/fail results read back.
3. **Differential testing** against a reference emulator (mGBA, headless) — compare the
   framebuffer hash and selected memory regions at frames 1, 10, 60, 300. The procedure is
   documented; the ROM never leaves the machine.
4. **Determinism.** Same input, same frame hash. No threads in the PPU hot path unless
   determinism is proven.

## Risks

| Risk | Mitigation |
| --- | --- |
| Indirect dispatch leaves holes | Runtime dispatch + interpreter fallback with per-address counters; close holes milestone by milestone |
| Interpreted tail jump keeps the game loop in the fallback; long runs are slow | Returns to the recorded site now pop correctly and long runs no longer abort; promoting the loop to recompiled code remains a performance task |
| Code copied to RAM at runtime | Detect copies into executable regions (M3), recompile the blob or interpret it |
| Literal pools decoded as code | Reachability-first traversal, ambiguity reported as data, explicit suspect list |
| RTC/Flash modelled wrong | Both are exercised by the game's own save and daily-event code; test with save/reload and clock roll-over |
| Audio timing drift | Sample rate derived from `SOUNDBIAS`, never hardcoded; FIFO timing tested against recording |
