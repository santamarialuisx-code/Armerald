# Testing

Armerald is a recompiler: a wrong instruction does not crash, it produces subtly wrong
native code three milestones later. The test strategy is therefore layered, and each layer
answers a different question.

| Layer | Question it answers | Where |
| --- | --- | --- |
| Unit tests | Does this encoding decode to the documented instruction? | `#[cfg(test)]` in every crate |
| Golden snapshots | Did the *text* of any instruction change? | `crates/armerald-arm/tests/snapshots/` |
| Real cartridge scan | Does the decoder survive 64 KiB of real code and data without panicking? | `crates/armerald-arm/tests/real_images.rs` |
| Analyzer graph | Does recursive descent find the right functions, resolve the right edges and classify data? | `crates/armerald-analyze/tests/analysis.rs` |
| Analyzer determinism | Is `symbols.json` byte-identical across runs? | same file |
| Code emission | Does each lowering rule produce the intended Rust? | `crates/armerald-codegen/tests/emission.rs` |
| Boot acceptance | Does the real generated module execute from the entry point without desynchronising? | `crates/emerald-gen/tests/boot.rs` |
| First-frame acceptance (M5) | Does the PPU render the cartridge's first real frame, deterministically? | `crates/emerald-gen/tests/m5_frame.rs` |
| Continuous execution (M6) | Does the game keep running after boot without an interpreter fault? | `crates/emerald-gen/tests/m6_continuous.rs` |
| Scripted input (M6) | Does a key press move the game past the boot screen? | `crates/emerald-gen/tests/m6_input.rs` |
| Save media and RTC (M6) | Does a configured save boot, advance the clock and reload byte-for-byte? | `crates/emerald-gen/tests/m6_save_rtc.rs` |
| Public test ROMs | Does the decoder survive *other people's* code? | `crates/armerald-arm/tests/real_images.rs`, `test-roms/` |
| Differential runs (M6+) | Does the emulated machine match a reference emulator? | planned |
| Determinism | Same input, same frame hash? | `crates/emerald-gen/tests/m5_frame.rs` (two independent runs) |

Nothing here is allowed to put a cartridge image or extracted game content in the
repository. Tests either synthesise their bytes or skip.

---

## Running the suite

```powershell
cargo test --workspace                              # everything that does not need a ROM
cargo clippy --all-targets --workspace -- -D warnings
cargo fmt --all -- --check
```

## Golden snapshots

`crates/armerald-arm/tests/disassembler_snapshots.rs` decodes hand-encoded blocks covering
every instruction class and compares the rendered text against committed `.txt` files. A
change in formatting or decoding shows up as a readable line diff.

* **Review the diff before updating.** A snapshot update is a behavioural commit.
* Regenerate after an intentional change:

  ```powershell
  $env:ARMERALD_UPDATE_SNAPSHOTS = "1"
  cargo test -p armerald-arm --test disassembler_snapshots
  Remove-Item Env:\ARMERALD_UPDATE_SNAPSHOTS
  ```

Plain files are used instead of a snapshot crate because the available ones depend on
`tempfile`/`console`, which pull `windows-sys` and therefore `dlltool` on a windows-gnu
toolchain (see `docs/ARCHITECTURE.md`, "Dependencies and toolchain policy").

## The real cartridge

Two tests in `crates/armerald-arm/tests/real_images.rs` use your own dump when it is
available and **skip with a note** when it is not:

```powershell
$env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
cargo test -p armerald-arm --test real_images -- --nocapture
```

* `first_64_kib_of_the_cartridge_decodes_without_panicking` walks the first 64 KiB in ARM
  and Thumb state and prints how many instructions and how many undefined encodings it saw.
  This is the M2 acceptance criterion (no panic, no crash on data).
  Measured on the Spanish dump: **ARM 16 384 instructions / 11.7 % undefined**, **Thumb
  31 582 instructions / 0.6 % undefined** — the ARM number is high because a flat walk
  decodes literal pools and packed data as if they were code, which is exactly what M3's
  reachability-first pass sorts out.
* `entry_point_matches_the_documented_dump` asserts the eight instructions at `0x08000204`
  against `docs/ROM.md`, so the dossier and the decoder cannot drift apart.

## The analyzer

`crates/armerald-analyze/tests/analysis.rs` builds 32 KiB synthetic cartridges byte by byte
— a valid header, hand-encoded instructions, and the literal pools or tables the test needs
— and asserts the graph, the byte classification, the unresolved list and the JSON schema.
The cases are: entry discovery and full byte accounting, both sides of a conditional branch,
literal pools as data, interworking through `bx`, an unknown indirect jump, an ARM branch
jump table, a split Thumb `mov pc` table with even and halfword-aligned case targets, undefined
encodings, IRQ handler installation, `CpuFastSet` copies, overlay application and name
collisions, determinism and schema, the markdown report, and the block bound.

The real cartridge is covered by two layers. The automated one skips with a note when no
dump is available (so CI is a no-op):

```powershell
$env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
cargo test -p armerald-analyze --test real_rom -- --nocapture
```

`crates/armerald-analyze/tests/real_rom.rs` runs the full analysis twice, checks the SHA-1
of the image, asserts the entry function and an IRQ handler were discovered, guards the
minimum function/code counts and byte accounting, and requires both `symbols.json`
renderings to be byte-identical.

The manual acceptance run additionally writes `gen/`:

```powershell
cargo run -p armerald-cli -- analyze "rom/Pokemon - Edicion Esmeralda (Spain).gba"
# rerun and compare hashes to prove determinism:
Get-FileHash gen/symbols.json -Algorithm SHA256
```

The measured transcript is recorded in `docs/ROADMAP.md` (M3).

## Code generation

Two layers, because lowering bugs and runtime bugs look different:

* `crates/armerald-codegen/tests/emission.rs` builds minimal valid images from hand-encoded
  words and checks the emitted Rust: one function per discovered entry, ARM/Thumb call
  linkage (`bl` return address, Thumb bit 0), literal-pool folding and its opt-out, PC
  arithmetic, the two edges of a conditional return, deterministic output, the ROM hash check
  and a faulting entry. It needs no cartridge and runs in milliseconds.
* `crates/emerald-gen/tests/boot.rs` is the M4 acceptance run. `emerald-gen`'s build script
  analyses the dump, applies `symbols.toml` and compiles a ~44 MB generated module as part of
  the crate; the test then executes it from `0x08000204` with a breakpoint on the second
  entry into the game's `WaitForVBlank` (the first completed VBlank-synchronised main-loop
  iteration). It asserts that every executed block is in `DISPATCH_BLOCKS`, that no indirect
  destination was unresolved, that no fault occurred, that the breakpoint address really
  holds `push {lr}` in the image, and that the interpreter fallback ran (the Flash library's
  copied routine and the IWRAM interrupt dispatcher). It skips with a note when the crate was
  built without `ARMERALD_ROM`.

```powershell
$env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
cargo test -p emerald-gen --test boot -- --nocapture
```

The first build after touching the runtime or the code generator takes about two minutes:
`cargo check -p emerald-gen` has to type-check the generated module. Subsequent runs are
under a second. `gen/generated.rs` is only a preview written by `armerald emit`; the build
script writes its own copy under `OUT_DIR` and caches it by `CODEGEN_VERSION` + ROM SHA-1 +
options, so bump `CODEGEN_VERSION` whenever the emitted text changes.

* `crates/emerald-gen/tests/m5_frame.rs` is the M5 acceptance run. It boots the same module
  and stops at the first observed frame that is not a uniform backdrop, asserting the measured
  frame index, FNV-1a pixel hash and palette size; it then boots a second, fresh runtime and
  asserts the same values. The frame is written to `gen/frames/first_real_frame.ppm` for
  visual inspection and never committed. Measured: frame 16, hash `6b7af8a983381260`, five
  colours — the copyright screen.

```powershell
$env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
cargo test -p emerald-gen --test m5_frame -- --nocapture
```

The M6 runs are:

```powershell
cargo test -p emerald-gen --test m6_continuous -- --nocapture
cargo test -p emerald-gen --test m6_input -- --nocapture
cargo test -p emerald-gen --test m6_save_rtc -- --nocapture
# ten thousand frames, about 2.8 emulated minutes:
cargo test -p emerald-gen --test m6_continuous -- --ignored --nocapture
```

`m6_save_rtc` boots the real image with a configured 128 KiB save, runs 200 frames (about
28 s), asserts that the emulated SII clock moved forward, flushes the Flash image and loads
it into a fresh runtime byte-for-byte. Unit tests in `armerald-rt` additionally bit-bang every
RTC command through the GPIO registers and exercise the Flash read-ID/bank/program/erase
state machine.

The player's persistence path is smoke-tested headlessly with
`ARMERALD_EXIT_AFTER_FRAMES=5`: it writes a 131 072-byte `.sav` and an 8-byte `.rtc` sidecar,
and a second run loads the same image without changing it.

For manual review, `cargo run -p armerald-player -- "<dump>.gba"` opens a 3× window and maps
arrows to the d-pad, Z/X to A/B, Enter to Start, Backspace to Select and A/S to L/R. The
player runs the game on a worker thread; the window never steps the runtime frame by frame.
It loads/writes the raw `.sav` next to the ROM (or a second argument) and keeps the RTC seed
in a `.rtc` sidecar.

`crates/armerald-rt` also carries PPU unit tests over synthetic buffers: forced blank, text
and affine backgrounds, bitmap modes 3/5 (including the backdrop outside the bitmap), OBJ
rendering over the backdrop, window edge semantics and the alpha/brightness formulas. They run
without a cartridge in milliseconds.

## BIOS HLE

`crates/armerald-rt/src/bios.rs` carries unit tests with hand-built streams for the formats
whose details are easy to get backwards: LZ77 flag polarity and biased displacement, RL run
flags and word padding, Huffman tree/bitstream layout and low-nibble-first 4-bit packing, and
BitUnPack's least-significant-first source units and zero-data offset flag. The formats were
checked against GBATEK and mGBA's BIOS implementation; the boot trace exercises the subset the
cartridge actually calls.

## Public test ROMs

These suites are the standard way to validate an ARM7TDMI implementation. They are **not**
vendored here and never will be: download them yourself and drop the `.gba` files into
`test-roms/` (git-ignored).

| Suite | Covers | Where to get it |
| --- | --- | --- |
| *gba-tests* | ARM, Thumb, BIOS, memory, save, PPU behaviour | `https://github.com/jsmolka/gba-tests` |
| *ARMWrestler* | ARM/Thumb instruction edge cases | `https://github.com/endrift/ARMWrestler` |
| *mGBA test suite* | Deep CPU/PPU/audio behaviour, with pass/fail screens | `https://github.com/mgba-emu/suite` |

At **M2** they are used as decoder fodder: `public_test_roms_decode_without_panicking` walks
up to 1 MiB of each image in both instruction sets and fails on any panic. At **M5** the same
files become execution tests — the runtime boots them and reads the pass/fail result the
suite writes to memory or displays.

## Differential testing (from M5)

The reference is mGBA in headless mode. The procedure, kept out of the repository because it
needs the cartridge and the emulator:

1. Run the recompiled build and mGBA from the same reset state.
2. Capture the framebuffer hash and a set of memory regions (IWRAM, EWRAM, OAM, palette) at
   frames 1, 10, 60 and 300.
3. Compare. Any mismatch is bisected with the trace log.

The cartridge never leaves the machine, and nothing from these runs is committed.

## Determinism

From M5 on: same input → same frame hash, every run. No wall-clock, no unseeded randomness,
no threads in the PPU hot path unless determinism is demonstrated. The RTC is seeded from the
runtime configuration, not from the host clock.
