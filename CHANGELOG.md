# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Milestones M2–M6 are in this section: the decoder covers the whole ARMv4T instruction set, the
analyzer turns the image into a function graph plus a coverage report, the code generator plus
runtime recompile and boot the cartridge, the runtime renders the first real frame, and M6 now
runs the game continuously and accepts scripted input past the boot screen. Measured
acceptance runs are in `docs/ROADMAP.md`.

### Added

- **Pixel-perfect native title frame and player integration.** The wgpu/WGSL backend now
  reconstructs the title screen with **0 differing pixels** out of 38 400 against the software
  PPU. Fixes include injecting the PPU's internal affine reference into the shader (the raw
  I/O array does not store it), the correct `BLDCNT` target-bit mask, and the GBA's integer
  5-bit alpha formula. The player now uses the native renderer by default and falls back per
  frame for unsupported scenes; `ARMERALD_BACKEND=software` forces the old PPU. In a fresh
  boot to frame 6000, 2697 frames were native and 3303 used the fallback.
- **Native renderer foundation and first wgpu frame.** `Frame` now carries a `DisplayFrame`
  (display registers, affine state, effects, palette, VRAM, OAM and the software reference).
  The new `armerald-gfx` crate defines `FrameState`/`Renderer` and a Vulkan/wgpu backend whose
  WGSL shader reconstructs text and affine backgrounds, sprites, priority and the backdrop
  from the raw GBA state. The title-screen parity harness measures 32.76 % differing pixels;
  blending/clouds and a few sprite placements still differ, so unsupported frames keep the
  software PPU fallback. Windows builds now use the MSVC toolchain because `wgpu`'s
  dependencies need import libraries that the GNU toolchain cannot generate here.
- **Optional gamepad support.** `armerald-player` polls an Xbox-compatible controller through
  the Windows XInput API and merges it with the keyboard: left stick or d-pad, A/B, Start/Back
  and LB/RB. Without a controller the frontend behaves exactly as before.
- **M6 input API and player.** `KEYINPUT`/`KEYCNT` are modelled (active-low register, IRQ
  enable and AND/OR mode, keypad IRQ 12); `Runtime::set_keypad` and `set_keypad_source` expose
  an active-high keypad, and `armerald-player` presents the framebuffer in a `minifb` window
  with a keyboard mapping. The game runs on a worker thread so the generated native call stack
  is never suspended mid-frame.
- **M6 input acceptance** (`crates/emerald-gen/tests/m6_input.rs`): 200 idle frames, an
  8-frame Start press and 180 more frames, all fault-free; the frame hash changes and the
  title/intro screen grows from 19 to 30 colours.
- **M6 Flash save media and SII RTC.** Flash 1 Mbit implements read-ID, bank select, byte
  program, 4 KiB sector erase and chip erase, tracks a dirty flag, and loads/stores raw
  128 KiB `.sav` images (64 KiB images are mirrored into both banks). The SII S-3511A clock is
  modelled as a three-wire GPIO device at `0x080000C4`, with command/data bit order, BCD
  date/time, status and deterministic advancement from emulated cycles. The erase state
  machine accepts the `FLASH1M_V103` driver's **second unlock sequence** (`AA`/`55` after
  `80`), which the game emits before `30`/`10`.
- **M6 save/RTC integration** (`crates/emerald-gen/tests/m6_save_rtc.rs`): boots with a
  configured save, runs 200 frames, checks the RTC advanced, flushes and reloads the image.
- **Player saves.** `armerald-player` loads/writes the raw `.sav` (default next to the ROM, or
  a second argument) and writes an 8-byte `.rtc` sidecar on exit.
- **M6 continuous-run regression** (`crates/emerald-gen/tests/m6_continuous.rs`): boots the
  cartridge and streams 600 frames by default (130 s in a debug build, last hash
  `7fc65d7ed479e813`, 22 colours), with a `--ignored` ten-thousand-frame stress run (1 983 s,
  last hash `b6ac157dd502ed10`, 20 colours). It is the regression for the interpreter
  call-stack leak below and skips without a dump.
- **Hardware runtime (`armerald-rt`), the M5 display and peripheral model.**
  - `ppu.rs`: modes 0–5, text and affine backgrounds (all screen sizes, scroll, flips, wrap,
    mosaic), bitmap modes 3/4/5 with the BG2 affine transform, 128 OBJ sprites (normal,
    affine, semi-transparent and OBJ-window modes, 1D/2D tile mapping), WIN0/WIN1/OBJ windows,
    alpha and brightness blending, screen-anchored mosaic, forced blank. Scanlines render at
    cycle 1006 so HBlank/VCount effects apply to the next line; the framebuffer is complete at
    VBlank.
  - `bus.rs`: generated `VCOUNT`/`DISPSTAT` reads, HBlank/VBlank/VCount timing and IRQs
    (HBlank on every line, HBlank DMA only on visible lines, VBlank flag on lines 160–226,
    edge-triggered LYC), four DMA channels with immediate/VBlank/HBlank/special timing and
    repeat semantics, accurate timers with prescalers/cascade/overflow IRQs, and `WAITCNT`
    wait states on data accesses.
  - `bios.rs`: `Halt`/`Stop`/`IntrWait`/`VBlankIntrWait` park the CPU and resume through the
    game's own interrupt handler; `SoftReset` unwinds as a restart request.
  - `Runtime::run_with` frame observer, `run_frames`, owned frames and a stable FNV-1a frame
    hash; all single-threaded and deterministic.
- **M5 acceptance test** (`crates/emerald-gen/tests/m5_frame.rs`): runs the cartridge until
  the first frame that is not a uniform backdrop, asserts the measured index/hash/palette,
  dumps `gen/frames/first_real_frame.ppm`, and repeats the run to prove determinism. Measured:
  frame 16, hash `6b7af8a983381260`, 5 colours, the copyright screen.
- **PPU unit tests**: forced blank, text and affine backgrounds, bitmap modes 3 and 5, sprite
  rendering, window edge semantics and the blending formulas.

### Changed

- **Player pacing follows the GBA frame rate and reports the two clocks separately.** The
  worker paces to the exact GBA frame (280896 cycles at 16777216 Hz, 59.7275 Hz) instead of a
  rounded 60 Hz, and the title bar now shows `Hz game` (emulated frame indices per second)
  next to `fps display` (frames actually presented). A slow window therefore drops presentation
  frames without being reported as a change in game speed.
- The interpreter now interworks on every PC load (`bx`, `pop {pc}`, `ldr pc`, `ldm {pc}`),
  selects ARM/Thumb from bit 0, and keeps `CPSR.T` in sync with its local mode. This fixes the
  sound engine returning to Thumb callers in ARM state and executing a literal pool as code.
- `Cpu::service_interrupts` preserves the interrupted `r0–r3`, `r12` and `lr` around the
  game's IRQ dispatcher, matching the BIOS vector that the runtime bypasses.
- The generated `entry` function resumes at `cpu.pc` instead of restarting the cartridge on
  every call; `CODEGEN_VERSION` is 14, so existing generated modules are rebuilt.
- `Runtime` now owns the `Cpu`/`Bus` and boots from the cartridge bytes; the generated module
  installs `is_recompiled`/`is_return_address` checks so the interpreter fallback can tell a
  native return from a return inside interpreted code.
- The interpreter fallback now advances the machine clock one instruction at a time, delivers
  completed frames to the observer and respects the instruction budget, while keeping its
  coarse 4096-instruction interrupt cadence so game timing does not change.
- `armerald-codegen` records `bx` return sites as native return addresses and bumps
  `CODEGEN_VERSION` so generated modules are rebuilt.
- The M4 boot acceptance trace numbers recorded in `docs/ROADMAP.md` changed because the bus
  now charges wait states and the interpreter services frames; the acceptance criteria still
  hold (see the M5 section).

### Fixed

- **Closing the player during an in-game save truncated the `.sav`.** The worker flushed the
  raw Flash image as soon as the window closed, so a save that was still writing sectors left
  fewer than the 14 sector signatures the game writes; on boot the game reported
  `Partida eliminada` (save data erased). The bus now exposes a Flash program/erase epoch and
  the player keeps emulating after the window closes until the epoch has been quiet for ten
  seconds, then flushes. A save written to completion reloads as `CONTINUAR` in the house.
- **PPU title-screen graphics.** Two OAM/affine decoding bugs corrupted the Pokémon logo and
  left parts of the title invisible. OAM `attr0` bit 13 selects 256-colour tiles and bit 12
  enables mosaic, but the renderer tested bit 12 for 256 colours and bit 11 for mosaic, so the
  256-colour logo sprites were fetched with 16-colour tiles. Affine backgrounds also read
  their tile map with the text-background block layout instead of the linear
  `tile_y * tiles_per_row + tile_x` map required by affine layers. The title screen now renders
  correctly, with unit tests for both cases.
- **`CpuSet`/`CpuFastSet` control bits were inverted.** GBATEK assigns bit 26 to the 32-bit
  transfer type and bit 24 to the fixed-source (fill) flag; the runtime had them the other way
  around. The sound driver's 2 KiB IWRAM copy of `SoundMainRAM` was therefore a fill and the
  game crashed as soon as it called the copied routine. Both routines now follow the hardware
  and return the advanced source/destination registers.
- **Interpreter call-stack leak.** The fallback only popped its call stack for `bx lr` and
  PC-write returns, so Thumb epilogues such as `pop {r0}; bx r0` — which the game's main loop
  uses everywhere — leaked one frame per call and aborted with `interpreter call depth
  exceeded` after a few seconds. Any control transfer that lands on the recorded return
  address now pops the stack. The 4M-instruction per-call cap was removed as well: the
  interpreted main loop is legitimately long-lived, and callers bound it with the instruction
  budget or the frame observer.
- **BIOS wait calls now deliver frames.** `Halt`/`Stop`/`IntrWait`/`VBlankIntrWait` advance
  the display clock while the CPU is parked; completed frames now reach the frame observer
  (and can stop the run) instead of being dropped until the next executed instruction.
- **Interpreter returns inside handlers.** A `bx lr` back into interpreted code (the IWRAM IRQ
  dispatcher calling a handler and the handler returning) is now continued in the same
  interpreter context instead of unwinding to the dispatcher and restarting it, which used to
  recurse until the call-depth limit.
- **Interpreter call-stack matching.** A return only pops the interpreter's call stack when it
  targets the recorded return site; `ldr pc, [table]` and `pop {pc}` used as jump tables/tail
  calls no longer desynchronise it.
- **DMA register semantics.** Transfers no longer rewrite `SAD`/`DAD`/`CNT_L` (hardware leaves
  them programmed), the enable bit clears only for non-repeat transfers, and HBlank DMA is not
  run during VBlank.

- **Code generator (`armerald-codegen`).** One Rust function per analysed function, with one
  `match cpu.pc` arm per basic block, native direct calls and tail calls, ARM/Thumb return
  addresses (Thumb `bl` sets bit 0 of `lr`), literal-pool folding (18 675 loads on this
  image), the two resolved jump-table idioms as bounds-checked Rust `match`es, the
  `DISPATCH_BLOCKS` table over all 37 880 blocks, `RETURN_ADDRESSES` for interpreted
  epilogues, and `dispatch`/`entry`/`is_recompiled_address` entry points. Options:
  `--no-fold-pools`, `--no-jump-tables`, `--deny-interpreter-fallback`.
- **Machine runtime (`armerald-rt`), the M4 bootstrap subset.** Memory bus with ROM/EWRAM/
  IWRAM/VRAM/palette/OAM/I-O regions and mirrors, unaligned-load rotation, 16-/32-bit I/O
  register semantics (including word writes to paired DMA registers), immediate DMA channels,
  timers, VBlank/HBlank/VCount lines and the IE/IF/IME controller, CPU modes with banked
  `sp`/`lr`/`spsr`, ARM flag primitives, and the SWI HLE (RegisterRamReset, Halt/Stop/
  IntrWait, Div/DivArm/Sqrt/ArcTan/ArcTan2, CpuSet/CpuFastSet, affine helpers, BitUnPack,
  LZ77, RL, Huffman, Diff8/Diff16, sound stubs). The GBATEK formats were fixed and checked
  against the image's data.
- **Interpreter fallback and IRQ bootstrap.** `Cpu::interpret` executes ARMv4T/Thumb code for
  RAM copies and unresolved destinations with its own call stack and counters, and the
  runtime takes interrupts through the game's own handler using a sentinel return address.
  Boot runs the Flash library's stack-copied Thumb routine and the IWRAM copy of the
  interrupt dispatcher through it.
- **`armerald emit`.** Runs the analyser and code generator and writes the module
  (`gen/generated.rs` by default), with `--symbols`, `--out`, `--no-fold-pools`,
  `--no-jump-tables` and `--deny-interpreter-fallback`.
- **In-process recompiler build.** `emerald-gen/build.rs` loads the image from
  `ARMERALD_ROM` (or `rom/`), analyses it, applies `symbols.toml`, generates the module,
  writes it to `OUT_DIR` and caches by `CODEGEN_VERSION` + SHA-1 + options. Without a dump it
  emits a placeholder so the workspace still builds.
- **Boot acceptance test.** `crates/emerald-gen/tests/boot.rs` compiles the 44 MB generated
  module and executes it from the entry point to the first completed VBlank-synchronised
  main-loop iteration: 221 771 block entries, 1 335 882 instructions, 35 BIOS calls, 8
  interrupts, 653 089 interpreted instructions, 0 faults, 0 unresolved destinations in the
  trace, all 333 executed blocks present in `DISPATCH_BLOCKS`. The image has no boot-path BIOS
  `Halt`, so the criterion is documented as the VBlank handshake instead.
- **Emission tests.** `crates/armerald-codegen/tests/emission.rs` checks the lowering rules
  over synthetic images (discovery, call linkage, Thumb `lr`, literal folding, conditional
  returns, determinism, hash mismatch, faulting entries).
- **Symbol overlay additions** for this image: `IntrMain` (`0x08000248`) and `WaitForVBlank`
  (`0x080008AC`), both verified by disassembly and runtime trace.

- **Static analyser (`armerald-analyze`).** Recursive descent from the reset vector, the
  header entry point, every direct `bl`, IRQ handlers installed at `0x03007FFC`, resolved
  constant `bx`/`ldr pc` tail calls, code pointers stored into writable RAM, literal-pool
  code pointers and function-pointer tables found in data the discovered code references.
  It builds basic blocks with typed terminators, splits blocks when a branch lands inside a
  decoded run, tracks constants to resolve indirect jumps, resolves ARM jump tables
  (`add pc, pc, rN, lsl #2` and `ldr pc, [pc, rN, lsl #2]`), and records every destination
  it cannot resolve. Speculative entries are validated before they are explored.
- **`symbols.toml` overlay.** Function names, data labels and comments are parsed from the
  documented TOML subset with line-addressed errors, Rust-identifier validation, duplicate
  and collision detection, and warnings for addresses the analysis did not discover.
- **`armerald analyze`.** Writes `symbols.json` (machine-readable function list, coverage
  buckets, unresolved destinations, copy sites, warnings) and `coverage.md` (human report
  with per-bank distribution and the full unresolved list). Deterministic: the same image
  and options produce byte-identical files. `--no-pointer-tables`, `--no-literal-pointers`
  and `--no-jump-tables` select conservative variants; `--out` and `--symbols` set paths.
- **Analyser test suite.** Fifteen end-to-end tests over hand-built 32 KiB cartridges:
  entry discovery, conditional branches, literal pools, interworking through `bx`, ARM and
  split Thumb jump tables (including halfword-aligned case targets), undefined encodings, IRQ
  handler detection, `CpuSet`/`CpuFastSet` copies, overlay application and collisions,
  determinism and report schema, and the block bound.
- **Analyser acceptance test on the real cartridge.** `tests/real_rom.rs` runs the full
  analysis twice when a dump is available, checks the SHA-1, the entry function, an IRQ
  handler, minimum function/code counts, byte accounting and byte-identical `symbols.json`;
  it skips with a note when the image is absent, so CI stays image-free.
- **Complete ARMv4 / Thumb-1 coverage.** ARM: `swp`/`swpb`, `cdp`, `mcr`/`mrc`, `ldc`/`stc`,
  and every remaining data-processing/transfer corner (`msr` register and immediate forms,
  rotated immediates, `rrx`, register-specified shifts). Thumb-1: `sxth`/`sxtb`/`uxth`/`uxtb`,
  `push`/`pop` register lists, `add`/`sub sp`, all ALU operations, both load/store families.
- **Explicit undefined-encoding handling.** `Op::Unsupported` became `Op::Undefined`: reserved
  patterns and ARMv5+ instructions (`blx` both forms, `clz`, `ldrd`/`strd`, `rev`/`rev16`/
  `revsh`, `bkpt`, `mcrr`/`mrrc`, comparisons without `S`) keep their raw bits instead of
  being decoded as something plausible.
- **Golden snapshots** of the disassembler over hand-encoded blocks covering every class,
  plus a deterministic arbitrary-data block (`crates/armerald-arm/tests/snapshots/`), with
  `ARMERALD_UPDATE_SNAPSHOTS=1` to regenerate them.
- **Real-image test harness**: walks the first 64 KiB of the cartridge in both instruction
  sets without panicking and asserts the documented entry point; skips cleanly when no
  image is available.
- **Public test ROM harness** for `test-roms/` (git-ignored): *gba-tests*, *ARMWrestler* and
  the *mGBA suite* are decoded end-to-end once dropped in place.
- **`docs/TESTING.md`**: the layered test strategy, how to obtain and use the public suites,
  and the differential-testing procedure.

### Changed

- **Split Thumb `mov pc` jump tables are now expanded.** Pointer-table validation follows a
  forward `b` from a case block to its shared epilogue, infers ARM/Thumb for the whole run
  instead of from one word, and accepts even (including halfword-aligned) Thumb targets from
  a validated table. This discovers 3 556 more functions and 108 005 more instructions on the
  Spanish image, and puts every split-table target in `DISPATCH_BLOCKS`. `scan_data_window`
  also no longer treats an odd Thumb pointer as a data window (it used to mark bytes inside
  an instruction as data).
- The analyser now models conditional returns (`bx<cond> lr`, `pop<cond> {pc}`) as
  `Terminator::ConditionalReturn` instead of an unconditional return, which adds the
  fall-through edge that the boot path needs.
- Thumb `bl` link registers carry bit 0 in the decoder, the analyzer's constant tracker and
  the generated code, matching the `pop {r0}; bx r0` epilogues.
- The workspace now depends on `armerald-analyze` from the CLI, and `armerald-arm` re-exports
  `CoprocessorOp` and `ExtensionKind` so consumers do not have to reach into the module.
- `rom-info` now reports the **header type** bytes (fixed value `0x96`, main unit code,
  device type) in both the table and `--json`, so the report covers every field the brief
  lists.
- The ARM register-form decoder now follows the ARM ARM decode table order, so `mul`/`mla`,
  multiply-long, `swp`, `mrs`/`msr` and the halfword family can no longer shadow each other.
- Comparison mnemonics require `S`; the reserved encodings without it are reported as
  undefined instead of rendering a misleading `cmp`.

### Fixed

- **Review fixes.** IRQ entry now honours the `CPSR.I` mask (it previously fired with
  interrupts disabled), unaligned 32-bit writes to the I/O window align down instead of
  landing on an odd register, and `emerald-gen`'s build cache is dropped when a placeholder
  module is written so a later build with the image regenerates instead of reusing it.
- **BIOS decompression formats.** Huffman used the wrong tree/bitstream offset and counted
  four-bit output in nibbles instead of bytes; BitUnPack consumed source units most
  significant first; RL did not zero-pad to a four-byte boundary; the Diff filters did not
  align the header read. All four now follow the mGBA/GBATEK behaviour and are covered by
  synthetic streams in `bios.rs`.
- **A dump from a different revision is refused at load time.** `emerald-gen` compares the
  image's SHA-1 with the one baked into the generated module and returns
  `BootError::Revision` instead of running mismatched code; the guard has a test.

- The reset vector is now required to be an **unconditional** ARM branch (`0xEA…`). The
  loader previously checked only bits 27:24, so a conditional branch or `bl` at offset 0
  was accepted and decoded as if it were a plain `b`.
- Thumb format 1 decoded the shift source from `Rd` instead of `Rs`.
- ARM single data transfers read bit 25 with the wrong polarity (a literal load such as
  `ldr r1, [pc, #0x10]` decoded as a register offset).
- Empty `msr` write masks and `ldrsb`/`ldrsh`-shaped encodings with the load bit clear are
  now rejected instead of being rendered as valid stores.

### Notes

- Measured on the Spanish dump: 4 526 functions, 156 629 instructions, 336 302 bytes of code
  (2.00 % of the image), 48 644 bytes of data, 22 suspect and 5 264 unresolved destinations.
  The rest of the 16 MiB cartridge is compressed data and stays unclassified. The exact
  transcript is in `docs/ROADMAP.md` (M3).

## [0.1.0] - 2026-11-30

Phase 0 + Phase 1: the project exists, compiles, is tested, and can already inspect the real
cartridge.

### Added

- **Workspace scaffold** — nine crates (`armerald-core`, `armerald-arm`, `armerald-analyze`,
  `armerald-codegen`, `armerald-hw`, `armerald-rt`, `armerald-player`, `emerald-gen`,
  `armerald-cli`), `rust-toolchain.toml` (stable + rustfmt + clippy), `rustfmt.toml`,
  `.editorconfig`, dual MIT/Apache-2.0 licenses and a GitHub Actions pipeline running
  `fmt`, `clippy -D warnings` and `test` on Linux and Windows.
- **`armerald-core`** — validated cartridge loader: power-of-two size check, header parsing
  (`title`, `game_code`, `maker_code`, `version`, `entry_point`, checksum), complement-check
  validation, SHA-1 of the image, cartridge-address ↔ file-offset mapping, and save-media
  detection by scanning for link-library signatures (`FLASH1M_V`, `FLASH512_V`, `FLASH_V`,
  `EEPROM_V`, `SRAM_V`, `SIIRTC_V`).
- **`armerald-arm`** — ARMv4T instruction model (`Instruction { condition, op }`) and
  decoders for ARM and Thumb-1 covering data processing, branches, `bx`, single/halfword/
  block transfers, multiplies, `mrs`/`msr` and `swi`; text rendering in canonical lowercase
  assembly; encodings that are not legal ARMv4T are preserved as `Op::Undefined` instead of
  being guessed.
- **`armerald-cli`** — the `armerald` binary with `rom-info` (table or `--json`) and
  `disasm` (`--mode arm|thumb`, `--addr`, `--count`), including interworking normalisation
  for odd Thumb addresses.
- **`armerald-hw`** — GBA memory map as data (`Region` with start/size/lookup over the real
  holes in the address space) and the addresses of the registers the runtime needs.
- **Skeletons** — `armerald-analyze` (analysis options + classification vocabulary),
  `armerald-codegen` (emission policy), `armerald-rt` (runtime configuration and address
  classification), `armerald-player` (presentation policy), `emerald-gen` (build script that
  emits a placeholder module into `OUT_DIR` which the crate `include!`s).
- **Documentation** — `docs/ROM.md` (Phase 0 dossier of the dump: size, SHA-1, header
  fields, entry point, save media, RTC), `docs/ARCHITECTURE.md`, `docs/HARDWARE.md`,
  `docs/ROADMAP.md` (M0–M7), `docs/LEGAL.md`, this changelog, and `symbols.toml` as the
  documented overlay template.

### Notes

- The cartridge image is the Spanish revision (`BPES`, SHA-1
  `fe1558a3dcb0360ab558969e09b690888b846dd9`); no address from `pret/pokeemerald` (`BPEE`)
  is used anywhere.
- `clap`'s `color`/`wrap_help` features and `tracing-subscriber`'s `ansi` feature are off:
  they would pull `windows-sys`, which requires `dlltool` on a windows-gnu toolchain. The
  workspace therefore builds with nothing but rustup on every platform.
- The Nintendo logo artwork is deliberately not reproduced; only its SHA-1 is pinned.

[Unreleased]: https://example.invalid/armerald/compare/v0.1.0...HEAD
[0.1.0]: https://example.invalid/armerald/releases/tag/v0.1.0
