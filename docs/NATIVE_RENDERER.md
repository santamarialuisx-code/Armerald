# Native renderer

Armerald started as a static recompiler plus a GBA hardware runtime. This document describes
the turn towards a **native port layer**: the recompiled game keeps running, but the display is
reconstructed by a native renderer instead of being emitted one PPU scanline at a time.

## What stays, what changes

The CPU side is already native Rust: the ROM's ARM code is translated at build time, and the
runtime owns the GBA bus, interrupts, DMA, timers, Flash, RTC and BIOS HLE. None of that is
rewritten by this track.

The PPU is the first replacement target. Instead of writing the final framebuffer pixel by
pixel, the runtime captures the display inputs at VBlank in [`DisplayFrame`]:

- `DISPCNT`, `BG0CNT`..`BG3CNT`
- scroll offsets and affine parameters/reference points
- `BLDCNT`/`BLDALPHA`/`BLDY`, mosaic and window registers
- palette, VRAM and OAM slices
- the software PPU's framebuffer, kept as the parity reference

[`armerald-gfx`](../crates/armerald-gfx/src/lib.rs) owns the backend-independent `FrameState`
and the `Renderer` trait. The first backend targets **wgpu/Vulkan** at the native 240x160
resolution and integer upscales it; a software backend remains the fallback while coverage is
incomplete.

## Renderer plan

1. **Frame capture (done).** `DisplayFrame` is attached to every `Frame`; `FrameState::capture`
   copies it into an owned snapshot.
2. **Parity harness.** Render the same frame with the software PPU and the native backend,
   compare pixels and hashes per scene (title, overworld, battle).
3. **Scene extraction.** Decode text/affine BG tilemaps and OAM into GPU draw data: tile
   atlas, palette lookup, layer order and sprite priorities.
4. **Effects.** Blend modes, windows, mosaic, forced blank; unsupported combinations fall back
   to the software frame for that frame.
5. **Presentation.** Render at 240x160 into a texture and integer-scale it; then move the
   window from `minifb` readback to a `winit`/`wgpu` surface if it pays for itself.
6. **Game-specific enhancements.** Widescreen, higher UI scale and 60 Hz logic are *not*
   generic GBA renderer features: they require per-game patches, so they come after parity.

## Toolchain

The renderer uses `wgpu` with the Vulkan backend. On Windows the project now pins the **MSVC**
Rust toolchain in `rust-toolchain.toml`; the previous `windows-gnu` toolchain needs `dlltool`
to generate import libraries for `wgpu`'s dependencies, and the bundled `dlltool` in this
environment cannot create them. Visual Studio 2022 Build Tools are required on Windows.

## Non-goals

- Rewriting the game from source. No source code is available; the game logic remains the
  recompiled cartridge.
- Making the renderer silently wrong. A frame the backend cannot reproduce uses the software
  PPU and is recorded as a parity failure, rather than being presented with missing effects.

## Status

- `armerald-gfx` crate, `FrameState` and `Renderer` trait: **done**.
- `DisplayFrame` capture attached to `Frame`: **done**.
- wgpu adapter probe, device and pipeline: **done**.
- First GPU frame: **done** — a full-screen WGSL shader reconstructs text/affine BG layers,
  sprites, priority and the backdrop from raw VRAM/OAM/palette.
- Title parity harness: **started**. The first measured title frame differs from the software
  PPU in 12 580 of 38 400 pixels (32.76 %); the Pokémon logo and the EDICIÓN ESMERALDA text
  are reconstructed, while clouds/blending and some sprite placement still differ.
- Remaining for pixel parity: layer/priority edge cases, cloud palette or blend behavior,
  affine-sprite coverage, windows and mosaic. Frames with those unsupported features return
  `Ok(None)` and must keep using the software PPU.

