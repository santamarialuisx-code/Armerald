# Armerald

**A**RM + Em**erald** — a static recompiler (AOT) for *Pokémon Edición Esmeralda* (Game Boy
Advance, Spanish revision) that turns the cartridge's ARM7TDMI code into native Rust.

No CPU interpreter in the hot path: the game's functions become Rust functions, LLVM
optimises them, and a runtime models the hardware the game talks to (screen, sound, timers,
DMA, interrupts, Flash save, real-time clock).

```text
.gba image ──► loader ──► decoder ──► analyzer ──► codegen ──► emerald-gen ──► armerald-player
  (yours)      core       arm         analyze       codegen       build.rs          rt + hw
```

## Status

| Milestone | Scope | State |
| --- | --- | --- |
| M0 | Workspace, toolchain, CI | ✅ done |
| M1 | Loader, `rom-info`, ARM/Thumb disassembler | ✅ done |
| M2 | Complete ARMv4 / Thumb-1 decoder | ✅ done |
| M3 | Static analysis, function discovery, coverage report | ✅ done |
| M4 | Rust code generation, runtime bootstrap, boot to first VBlank | ✅ done |
| M5 | Hardware runtime: PPU, display/IRQ/DMA/timer timing, BIOS wait calls, frames | ✅ done |
| M6 | Playable: title → intro → first battle, save/load | 🚧 in progress |
| M7 | Audio, input, save states, packaging | ⏳ planned |

M0–M5 are done: every crate exists, `rom-info` and `disasm` work against the real
cartridge, the ARMv4T decoder is complete (undecodable encodings are reported as
`undefined`, never guessed), `armerald analyze` discovers 8 083 functions (including the
split Thumb `mov pc` tables) and writes `symbols.json` plus a coverage report that lists
every destination it could not resolve, `emerald-gen` recompiles the whole image into a
44 MiB Rust module that boots from the cartridge entry point to the first
VBlank-synchronised main-loop iteration, and the M5 runtime renders the first real frame:
the game's copyright screen at frame 16, deterministic hash `6b7af8a983381260`. The test
suite is green. See [`docs/ROADMAP.md`](docs/ROADMAP.md) for the measured runs and the M6
interpreter-coverage limit.

M6 has started: the interpreter call-stack leak in Thumb `pop {r0}; bx r0` epilogues is fixed,
the per-call instruction cap is gone, and the ARM/Thumb interworking and IRQ register bugs
that corrupted the sound engine are fixed. The cartridge now runs continuously and a scripted
Start press moves it past the boot/copyright screen into the title/intro sequence. A minimal
player is available:

```powershell
cargo run -p armerald-player -- "rom/Pokemon - Edicion Esmeralda (Spain).gba"
# optional explicit save path:
cargo run -p armerald-player -- "rom/Pokemon - Edicion Esmeralda (Spain).gba" "save/emerald.sav"
```

Keys: arrows = d-pad, Z = A, X = B, Enter = Start, Backspace = Select, A = L, S = R. An Xbox-style controller is optional: left stick or d-pad = d-pad, A = A, B = B, Start = Start, Back = Select, LB/RB = L/R. The window uses the reconstructed wgpu/Vulkan renderer by default and falls back to the software PPU for frames it cannot model yet; set `ARMERALD_BACKEND=software` to force the old path. The title bar shows the emulated game clock (`Hz game`, fixed at the GBA's 59.7275 Hz) separately from the window's presentation rate (`fps display`), so a slow window does not change the game speed. Closing the window while the game is saving keeps the emulator running until the Flash write has been quiet for ten seconds, then flushes the `.sav`. Use a release build for real-time speed (`cargo run --release -p armerald-player -- ...`).
The player reads and writes a raw 128 KiB `.sav` next to the ROM (or a second argument path)
and keeps the emulated clock in a `.rtc` sidecar. Flash 1 Mbit, the SII RTC and the portable
save file are implemented; the ten-minute save/reload acceptance is the remaining M6 step.

## Requirements

* **Rust stable ≥ 1.85**, edition 2024 (`rust-toolchain.toml` pins the toolchain).
* **Windows:** the MSVC Rust toolchain and Visual Studio 2022 Build Tools. The native
  renderer uses `wgpu`/Vulkan; the older `windows-gnu` toolchain cannot generate the import
  libraries its dependencies need (`dlltool`). Linux uses the default Rust toolchain.
* No game assets are needed to build the CLI or the runtime tests; the cartridge is supplied
  through `ARMERALD_ROM` or `rom/`.
* **Your own cartridge dump.** You must dump your own copy of the game; see
  [`docs/LEGAL.md`](docs/LEGAL.md).

## Getting started

1. Put your dump where the documentation expects it (the path is arbitrary; the CLI takes
   any path, and `rom/` is git-ignored):

   ```text
   rom/Pokemon - Edicion Esmeralda (Spain).gba
   ```

2. Build and inspect it:

   ```powershell
   cargo build --workspace
   cargo run -p armerald-cli -- rom-info "rom/Pokemon - Edicion Esmeralda (Spain).gba"
   ```

   ```text
   File             rom/Pokemon - Edicion Esmeralda (Spain).gba
   Size             16777216 bytes (16 MiB)
   SHA-1            fe1558a3dcb0360ab558969e09b690888b846dd9
   Title            "POKEMON EMER"
   Game code        "BPES"
   Maker code       "01"
   Version          0x00
   Header type      fixed value 0x96, main unit 0x00, device type 0x00
   Header checksum  0x64 (valid)
   Entry point      0x08000204
   Nintendo logo    present (sha1 17daa0fec02fc33c0f6abb549a8b80b6613b48ee)
   Save media       Flash 1 Mbit (128 KiB) — FLASH1M_V103 at 0x089A5674
   Real-time clock  SIIRTC_V001 at 0x089A579C
   ```

3. Disassemble the entry point:

   ```powershell
   cargo run -p armerald-cli -- disasm "rom/Pokemon - Edicion Esmeralda (Spain).gba" --mode arm --addr 0x08000204 --count 8
   ```

   ```text
   08000204  e3a00012  mov r0, #0x12
   08000208  e129f000  msr cpsr_fc, r0
   0800020C  e59fd028  ldr sp, [pc, #0x28]
   08000210  e3a0001f  mov r0, #0x1f
   08000214  e129f000  msr cpsr_fc, r0
   08000218  e59fd018  ldr sp, [pc, #0x18]
   0800021C  e59f101c  ldr r1, [pc, #0x1c]
   08000220  e28f0020  add r0, pc, #0x20
   ```

4. Discover the functions and classify the image:

   ```powershell
   cargo run -p armerald-cli -- analyze "rom/Pokemon - Edicion Esmeralda (Spain).gba"
   ```

   ```text
   functions    8 083 (20 ARM, 8 063 Thumb)
   instructions 264 638
   coverage     code 569 253 B (3.39 %) · data 91 161 B (0.54 %) · copied 0 B · suspect 2 B · unknown 16 116 800 B
   unresolved   8 293 destinations
   symbols      overlay 'symbols.toml' applied
   wrote        gen/symbols.json
                gen/coverage.md
   ```

   `gen/coverage.md` explains every bucket, shows the per-bank distribution and lists every
   destination the traversal could not resolve; `gen/symbols.json` is the function list
   that code generation consumes. Most of the 16 MiB cartridge is compressed data, so
   it stays unclassified instead of being guessed as code.

5. Generate Rust for the whole image and inspect it:

   ```powershell
   cargo run -p armerald-cli -- emit "rom/Pokemon - Edicion Esmeralda (Spain).gba"
   ```

   ```text
   functions    8 083 (37 880 basic blocks, 264 638 instructions)
   emission     45 795 016 bytes (18 675 pc-relative loads folded)
   symbols      overlay 'symbols.toml' applied
   analysis     8 293 unresolved destinations
   wrote        gen/generated.rs
   ```

   The split Thumb `mov pc` tables the analyzer used to reject are now expanded, including
   even and halfword-aligned Thumb entries; all of their targets are in `DISPATCH_BLOCKS`.
   The unresolved count lists dynamic callback sites (function pointers loaded from RAM), not
   a measure of how much code is interpreted at run time.
   `emerald-gen` runs the same pipeline from its `build.rs`; `cargo test -p emerald-gen
   --test boot -- --nocapture` executes the result from the entry point until the first
   completed VBlank iteration (currently 903 035 block entries, 2 942 288 instructions,
   46 BIOS calls, 24 interrupts, 210 080 interpreted instructions, 0 faults), and
   `cargo test -p emerald-gen --test m5_frame -- --nocapture` renders the first real frame
   and writes `gen/frames/first_real_frame.ppm`. See `docs/ROADMAP.md` M4/M5 for the traces.

### Commands

| Command | Description |
| --- | --- |
| `armerald rom-info <rom> [--json]` | Header, SHA-1, entry point, logo check, save media and RTC driver. Exits non-zero when the image is invalid. |
| `armerald disasm <rom> --mode arm\|thumb --addr <addr> --count <n>` | Disassembles `n` instructions from an absolute address. Thumb addresses with bit 0 set are normalised (interworking). |
| `armerald analyze <rom> [--out <dir>] [--symbols <file>]` | Recursive descent from the reset, calls, interrupts and pointers; writes `<dir>/symbols.json` and `<dir>/coverage.md` (default `<dir>` is `gen`). `--no-pointer-tables` / `--no-literal-pointers` / `--no-jump-tables` run the conservative variants. |
| `armerald emit <rom> [--out <dir>] [--symbols <file>] [--no-fold-pools] [--no-jump-tables] [--deny-interpreter-fallback]` | Runs the analyser and the code generator and writes `<dir>/generated.rs` (default `gen`). The same output `emerald-gen`'s build script compiles. |
| `-v` / `-vv` | Info / debug logging (`RUST_LOG` also works). |

## Repository layout

```text
Cargo.toml                 workspace root, pinned dependencies
rust-toolchain.toml        stable + rustfmt + clippy
crates/
  armerald-core/           cartridge loading, header, SHA-1, save-media detection
  armerald-arm/            ARMv4T decoder + assembly text
  armerald-analyze/        CFG, function discovery, coverage           (M3)
  armerald-codegen/        Rust emission                               (M4)
  armerald-hw/             memory map and register addresses
  armerald-rt/             bus, PPU, timers, DMA, IRQ, BIOS HLE, frames  (M4–M5)
  armerald-player/         window, audio, input, frame loop              (M6–M7)
  armerald-gfx/            native frame state and renderer backends     (native renderer)
  emerald-gen/             the game crate; build.rs drives the recompiler (M4)
  armerald-cli/            the `armerald` binary
docs/                      ROM dossier, architecture, hardware, roadmap, legal
symbols.toml               editable symbol overlay (generated names → human names)
rom/                       place your own dump here (git-ignored)
gen/                       intermediate recompiler output (git-ignored)
```

## Development

```powershell
cargo fmt --all
cargo clippy --all-targets --workspace -- -D warnings
cargo test --workspace
```

CI runs the same three checks on Linux and Windows. The suite never needs the cartridge: the
loader is exercised with a synthetic 16 MiB fixture and the disassembler with hand-encoded
blocks. Four extra layers light up when the files are present:

```powershell
# Walk the first 64 KiB of your own dump in both instruction sets.
$env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
cargo test -p armerald-arm --test real_images -- --nocapture

# Analyse the cartridge twice and assert the graph and symbols.json are deterministic.
cargo test -p armerald-analyze --test real_rom -- --nocapture

# Compile the generated module and boot it to the first VBlank-synchronised iteration.
cargo test -p emerald-gen --test boot -- --nocapture

# Regenerate the disassembler golden files after an intentional change.
$env:ARMERALD_UPDATE_SNAPSHOTS = "1"
cargo test -p armerald-arm --test disassembler_snapshots
```

Public CPU test ROMs (*gba-tests*, *ARMWrestler*, the *mGBA suite*) can be dropped into the
git-ignored `test-roms/` directory; see [`docs/TESTING.md`](docs/TESTING.md).

## Documentation

* [`docs/ROM.md`](docs/ROM.md) — the dump dossier: size, SHA-1, header, save media, RTC.
* [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — crates, data flow, the three hard
  problems, decoder conventions.
* [`docs/HARDWARE.md`](docs/HARDWARE.md) — memory map, PPU/APU/DMA/IRQ, Flash and SII clock.
* [`docs/ROADMAP.md`](docs/ROADMAP.md) — milestones, acceptance criteria, validation.
* [`docs/TESTING.md`](docs/TESTING.md) — test layers, golden snapshots, public test ROMs.
* [`docs/LEGAL.md`](docs/LEGAL.md) — scope, trademarks, credits.

## Legal

Armerald ships **no ROM and no game assets**, and never will. Bring your own dump. *Pokémon*
and *Game Boy Advance* are trademarks of their respective owners; this project is not
affiliated with Nintendo, Creatures Inc., GAME FREAK inc. or The Pokémon Company. See
[`docs/LEGAL.md`](docs/LEGAL.md).

## Credits

`pret/pokeemerald` for behavioural documentation of the USA revision (our cartridge is
`BPES`; no address or symbol is taken from it), GBATEK for hardware behaviour, the ARM7TDMI
reference manual for encodings, and mGBA as the differential-testing reference.

## License

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE), at your option.

