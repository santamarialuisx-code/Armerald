# ROM dossier — *Pokémon Edición Esmeralda* (Spain)

**Status:** Phase 0 reconnaissance complete.
**Role of this document:** it is the project's source of truth for the cartridge image.
Every address, signature and size that Armerald relies on is recorded here, and every
value below was obtained by inspecting the user's own dump. Nothing comes from
`pret/pokeemerald`, which describes the USA revision (`BPEE`) and therefore shares
neither addresses nor layouts with this image.

---

## 1. The dump under test

| Property | Value |
| --- | --- |
| File (as found in the working tree) | `Pokemon - Edicion Esmeralda (Spain)/Pokemon - Edicion Esmeralda (Spain).gba` |
| Expected location for the toolchain | `rom/Pokemon - Edicion Esmeralda (Spain).gba` |
| Size | 16 777 216 bytes (16 MiB, `2^24`) |
| SHA-1 | `fe1558a3dcb0360ab558969e09b690888b846dd9` |
| MD5 *(informational only, not used by the toolchain)* | `67b770405f7b87589e0342513b25fe9b` |

The size and SHA-1 **match** the values given in the project brief (§2), so this is the
expected Spanish revision and not a different dump, a trimmed image or a patched ROM.

> **Handling rule.** The cartridge image is never copied, moved, renamed, committed or
> uploaded by Armerald. It stays where the user put it, is referenced only by path, and
> is excluded by `.gitignore` (`*.gba`, `/rom/*`, and the dump directory itself). The
> toolchain accepts *any* path given on the command line, which is why Phase 0 could be
> verified without relocating the file into `rom/`.

---

## 2. Cartridge header (`0x0000`–`0x00BF`)

| Offset | Size | Field | Raw bytes | Decoded value |
| --- | --- | --- | --- | --- |
| `0x0000` | 4 | Entry point (ARM branch) | `7F 00 00 EA` | `EA00007F` → branch to **`0x08000204`** |
| `0x0004` | 156 | Nintendo logo | starts `24 FF AE 51 69 9A A2 21` | present (SHA-1 `17daa0fec02fc33c0f6abb549a8b80b6613b48ee`) |
| `0x00A0` | 12 | Game title | `50 4F 4B 45 4D 4F 4E 20 45 4D 45 52` | `POKEMON EMER` (no trailing padding byte) |
| `0x00AC` | 4 | Game code | `42 50 45 53` | `BPES` — **Spain** (`BPEE` is USA: do not mix them) |
| `0x00B0` | 2 | Maker code | `30 31` | `01` (Nintendo) |
| `0x00B2` | 1 | Fixed value | `0x96` | `0x96` ✓ |
| `0x00B3` | 1 | Main unit code | `0x00` | `0x00` ✓ |
| `0x00B4` | 1 | Device type | `0x00` | `0x00` (no debugger/RTC bit claimed here) |
| `0x00B5` | 7 | Reserved | all `00` | zeroed |
| `0x00BC` | 1 | Software version | `0x00` | revision 0 |
| `0x00BD` | 1 | Complement check | `0x64` | see below |
| `0x00BE` | 2 | Reserved | all `00` | zeroed |

### 2.1 Header checksum — **valid**

The complement check is `-(sum(0xA0..=0xBC) + 0x19) & 0xFF`:

```
stored     0x64
computed   0x64      -> valid
```

### 2.2 Entry point

`0x0000` holds `0xEA00007F`, an unconditional ARM `B`: `target = 0x08000000 + 0x08 + (0x7F << 2)`
= **`0x08000204`**. Everything downstream (CFG roots in M3, first executable fetch in M4)
starts from this address.

### 2.3 Nintendo logo

The region is intact. Armerald does **not** embed the 156-byte logo artwork; it compares
the SHA-1 of the region against the pinned digest above, which validates the image without
redistributing the trademark. `rom-info` reports the result but does not reject the ROM on
a logo mismatch, because legally patched/homebrew images may replace it.

---

## 3. Code layout at the start of the cartridge

| Range | Contents |
| --- | --- |
| `0x00C0`–`0x001FF` | Padding (every sampled byte is `0x00`) |
| `0x000204` | First instruction (entry point) |

First eight instructions (decoded by inspection, ARM state, byte order little-endian):

```
0x08000204  E3A00012  mov    r0, #0x12
0x08000208  E129F000  msr    CPSR_fc, r0        ; enter IRQ mode (M = 0b10010)
0x0800020C  E59FD028  ldr    sp, [pc, #0x28]
0x08000210  E3A0001F  mov    r0, #0x1F
0x08000214  E129F000  msr    CPSR_fc, r0        ; enter SYS mode (M = 0b11111)
0x08000218  E59FD018  ldr    sp, [pc, #0x18]
0x0800021C  E59F101C  ldr    r1, [pc, #0x1C]
0x08000220  E28F0020  add    r0, pc, #0x20
```

This is the classic CRT/`crt0` prologue: it sets up the IRQ and system stacks from
PC-relative literal pools before touching any game code. Two consequences for the
recompiler:

1. **`msr CPSR_*` is real here.** The recompiler must model the register banks (or at least
   the stack pointers per mode) from the very first instructions, not as a later refinement.
2. **PC-relative literal loads appear before any branch.** Literal-pool resolution has to
   work at the entry point itself, not only deep inside game code.

---

## 4. Save media and real-time clock

The image carries the library signature strings that identify its save driver. They are
searched as raw bytes (the strings are not NUL-terminated C strings):

| Signature | File offset | Cartridge address | Meaning |
| --- | --- | --- | --- |
| `FLASH1M_V103` | `0x009A5674` | `0x089A5674` | Save driver for **Flash 1 Mbit (128 KiB)** |
| `SIIRTC_V001` | `0x009A579C` | `0x089A579C` | **SII real-time clock** driver (GPIO bit-banged protocol) |

A second, *compressed* copy of both signatures lives around `0x009C26E2` / `0x009C2805`
(inside the LZ77-compressed data block that stores the same libraries), which is why a
naive byte scan finds more than one hit; the uncompressed copies above are the canonical
ones.

**Absent**, and therefore ruled out:

* `EEPROM_V*` — not present
* `SRAM_V*` — not present
* `FLASH512_V*` / `FLASH_V*` — not present

### Consequences

* Save backend must be **Flash 1 Mbit**, using the `flash1m` command set exposed by
  `FLASH1M_V103` (bank switching at `0x0E000000`/`0x0F000000`, command writes to
  `0x0E005555`, sector erase at 4 KiB).
* The **RTC must be emulated for real** through the SII/GPIO protocol on the `0x080000C4`
  register pair (`SIOCNT`/data bits) — not stubbed, not zeroed. Emerald reads the clock for
  daily events, tides and the *Berry Glitch* repair logic.
* There is no battery-less alternative to model: the game will exercise both.

---

## 5. What this means for the rest of the project

1. **No hardcoded addresses from `pret/pokeemerald`.** Function names are generated
   (`sub_08xxxxxx`) and can be given friendly names through the versioned
   `symbols.toml` overlay.
2. **Paths contain spaces and parentheses.** Every script and command line quotes them.
3. **The ROM is 16 MiB**, so `0x08000000`–`0x08FFFFFF` maps one-to-one onto file offsets
   `0x000000`–`0xFFFFFF` (no mirroring, no bank switching for reads).
4. **The image is compressed in places.** Any tool that assumes plaintext strings will
   miss half the data; the analyzer (M3) must classify compressed blobs as data.

---

## 6. How to re-verify all of the above

```powershell
# Identity of the dump
(Get-Item 'rom/Pokemon - Edicion Esmeralda (Spain).gba').Length     # 16777216
(Get-FileHash 'rom/Pokemon - Edicion Esmeralda (Spain).gba' -Algorithm SHA1).Hash

# Header, checksum and save-media detection through the project's own tool
cargo run -p armerald-cli -- rom-info 'rom/Pokemon - Edicion Esmeralda (Spain).gba'

# Entry point, decoded by the project's own disassembler
cargo run -p armerald-cli -- disasm 'rom/Pokemon - Edicion Esmeralda (Spain).gba' \
    --mode arm --addr 0x08000204 --count 8
```

The `rom-info` output includes the SHA-1, the header checksum verdict, the logo digest, the
entry point and the detected save media, so the document above and the binary verdict can
be compared field by field.
