# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Milestone M2: the decoder now covers the whole ARMv4T instruction set.

### Added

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

- `rom-info` now reports the **header type** bytes (fixed value `0x96`, main unit code,
  device type) in both the table and `--json`, so the report covers every field the brief
  lists.
- The ARM register-form decoder now follows the ARM ARM decode table order, so `mul`/`mla`,
  multiply-long, `swp`, `mrs`/`msr` and the halfword family can no longer shadow each other.
- Comparison mnemonics require `S`; the reserved encodings without it are reported as
  undefined instead of rendering a misleading `cmp`.

### Fixed

- Thumb format 1 decoded the shift source from `Rd` instead of `Rs`.
- ARM single data transfers read bit 25 with the wrong polarity (a literal load such as
  `ldr r1, [pc, #0x10]` decoded as a register offset).
- Empty `msr` write masks and `ldrsb`/`ldrsh`-shaped encodings with the load bit clear are
  now rejected instead of being rendered as valid stores.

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
