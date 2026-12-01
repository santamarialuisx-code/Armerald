# Legal

## What this project is

Armerald is a **static recompiler**: a tool that translates the ARM7TDMI machine code found
in a *user-owned* cartridge into native Rust source code, plus a runtime that models the
console's peripherals. It is an interoperability and preservation project, written from
scratch from publicly documented hardware behaviour (GBATEK, the ARM7TDMI reference manual).

## What this repository contains, and what it does not

**Contains:**

* Source code of the recompiler, the analyzer, the runtime and the frontend.
* Documentation about the GBA hardware and about one specific cartridge dump.
* Test fixtures that are *synthetic*: generated 16 MiB images with invented content.
* The SHA-1 of the cartridge image and of the Nintendo logo region, used for validation.

**Does not contain, and will not:**

* The cartridge image (`.gba`), in any form: original, patched, compressed or split.
* Extracted game assets: sprites, tilesets, palettes, music, sound samples, map data,
  script text, or any compressed archive taken from the image.
* The Nintendo logo artwork. Only its SHA-1 digest is pinned, which validates a header
  without reproducing the trademark.
* Save files, symbol maps or memory dumps derived from the game.

`.gitignore` excludes `rom/`, `*.gba`, `*.sav`, `*.sym`, `gen/` and `target/` from the very
first commit so that a local image can never be committed by accident.

## What you need

You must own a lawfully obtained copy of *Pokémon Edición Esmeralda* (Spain) and dump it
yourself with your own hardware. Armerald does not download ROMs, does not ship ROMs, and
does not help you obtain them. Put your dump in `rom/` (git-ignored) and pass its path to the
CLI.

## Trademarks and copyrights

* *Pokémon* is a trademark of Nintendo / Creatures Inc. / GAME FREAK inc.
* Game Boy Advance and Nintendo are trademarks of Nintendo.
* The game code and assets in the cartridge are copyrighted by their respective owners.

Armerald is **not affiliated with, endorsed by, or sponsored by** Nintendo, Creatures Inc.,
GAME FREAK inc. or The Pokémon Company. It is a technical research project about
recompilation, carried out by reverse-engineering a cartridge the author owns.

Generated code is derived from the user's own cartridge and stays on the user's machine
(`gen/`, `OUT_DIR`). It is not distributed by this project, and it must not be redistributed
by users either: distributing a recompiled build of the game is distributing the game.

## Credits and references

* **pret/pokeemerald** — the community's decompilation of the *USA* revision. Used as
  documentation for *behaviour* (what the code does), never for addresses or symbols: our
  cartridge is `BPES` and shares neither layout nor addresses. See `docs/ROM.md`.
* **GBATEK** (Martin Korth) — the reference for GBA hardware behaviour.
* **ARM7TDMI Technical Reference Manual** — instruction encodings and pipeline semantics.
* **mGBA** — reference emulator used for differential testing (never bundled).
* **pokeemerald-expansion**, **ARMWrestler**, **gba-tests** — public test material whose
  usage is documented in `docs/ROADMAP.md`; none of it is vendored here.

## License

Armerald's own source code is dual-licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and
`LICENSE-APACHE`). That license covers this project's code only; it cannot and does not grant
any rights over the game or its assets.
