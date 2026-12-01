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

## M3 — Static analysis · **planned**

Recursive descent from known roots, jump tables, interworking, data-vs-code.

* Roots: entry point, IRQ handler pointers, vector tables, literal pools that point into
  the cartridge.
* Jump tables: `add pc, pc, rn, lsl #2` followed by a table of offsets; `tbb`-style patterns
  do not exist on ARMv4T.
* ARM/Thumb switching from `bx`/`blx` bit 0 and from literal values.
* `symbols.toml` overlay applied on top of generated names.
* Coverage report: percentage of ROM bytes classified, explicit list of unresolved
  destinations.

Acceptance: `armerald analyze` writes `symbols.json` plus a coverage summary.

## M4 — Code generation · **planned**

* One Rust `fn` per detected function; basic blocks as labelled loops; direct calls where
  the target is known; dispatch table otherwise.
* PC-relative loads folded to constants when the pool is static.
* `emerald-gen/build.rs` runs the analyzer + code generator in-process, caches by ROM SHA-1
  in `OUT_DIR`, and writes `generated.rs`.
* Interpreter fallback only for destinations the analyzer could not resolve, with a counter.

Acceptance: `cargo check` of the generated crate, then execution from the entry point until
the first `Halt` without desynchronising (verified against the runtime's trace).

## M5 — Hardware runtime · **planned**

Bus with wait states, timers, IRQ controller, DMA, PPU with per-scanline timing and IRQ, and
the BIOS HLE subset (`Halt`, `IntrWait`, `VBlankIntrWait`, `CpuSet`, `CpuFastSet`, the
decompression routines, `Div`, `Sqrt`, `SoundBias`, …).

Order of work: `Halt`/`IntrWait` → IRQ → DMA → PPU (text modes first) → BIOS maths and
decompression.

Acceptance: the cartridge reaches the VBlank loop and shows the first real frame.

## M6 — Playable · **planned**

Title screen → intro → new game → Littleroot Town → first battle. Flash 1 Mbit save with the
SII clock emulated and a portable `.sav`.

Acceptance: a ten-minute session without a crash, save and reload.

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
| Code copied to RAM at runtime | Detect copies into executable regions (M3), recompile the blob or interpret it |
| Literal pools decoded as code | Reachability-first traversal, ambiguity reported as data, explicit suspect list |
| RTC/Flash modelled wrong | Both are exercised by the game's own save and daily-event code; test with save/reload and clock roll-over |
| Audio timing drift | Sample rate derived from `SOUNDBIAS`, never hardcoded; FIFO timing tested against recording |
