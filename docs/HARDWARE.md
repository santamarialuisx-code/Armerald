# Hardware

Reference notes for the Game Boy Advance as `armerald-rt` and `armerald-hw` need it. Values
follow GBATEK; anything that is *specific to this cartridge* (save media, RTC) was confirmed
against the dump itself and is recorded in [`ROM.md`](ROM.md).

The machine: an ARM7TDMI at 16.78 MHz (16 MiB cores + 64 KiB work RAM + 96 KiB VRAM), a
custom PPU driving a 240×160 LCD at ~59.73 Hz, four DMA channels, four timers, two 8-bit
DAC channels fed by DMA FIFOs, a serial port, and a cartridge bus that can hold up to 32 MiB
of ROM plus battery-backed save memory.

---

## 1. Address map (CPU view)

| Region | Start | End | Size | Notes |
| --- | --- | --- | --- | --- |
| BIOS | `0x00000000` | `0x00003FFF` | 16 KiB | Read-protected: reading it from code returns prefetched data |
| *(unmapped)* | `0x00004000` | `0x01FFFFFF` | — | — |
| EWRAM | `0x02000000` | `0x0203FFFF` | 256 KiB | 16-bit bus, 2 wait states (1 with `WAITCNT` prefetch) |
| *(unmapped)* | `0x02040000` | `0x02FFFFFF` | — | — |
| IWRAM | `0x03000000` | `0x03007FFF` | 32 KiB | 32-bit bus, no wait states |
| *(unmapped)* | `0x03008000` | `0x03FFFFFF` | — | — |
| I/O | `0x04000000` | `0x040003FE` | 1 KiB | All hardware registers |
| Palette | `0x05000000` | `0x050003FF` | 1 KiB | 256 BG + 256 OBJ entries, BGR555 |
| VRAM | `0x06000000` | `0x06017FFF` | 96 KiB | Tiles/maps/frames, mode-dependent banking |
| OAM | `0x07000000` | `0x070003FF` | 1 KiB | 128 sprites × 8 bytes |
| ROM (WS0) | `0x08000000` | `0x09FFFFFF` | 32 MiB | First wait-state area |
| ROM (WS1) | `0x0A000000` | `0x0BFFFFFF` | 32 MiB | Mirror, second wait-state area |
| ROM (WS2) | `0x0C000000` | `0x0DFFFFFF` | 32 MiB | Mirror, third wait-state area |
| Save media | `0x0E000000` | `0x0E00FFFF` | 64 KiB | SRAM or Flash window; EEPROM sits on the serial port |
| *(unmapped)* | `0x0E010000` | `0xFFFFFFFF` | — | — |

The three ROM mirrors are the same bytes at different wait states; `WAITCNT` selects the
timing. Our cartridge is 16 MiB, so each mirror decodes only the first 16 MiB meaningfully.

`armerald_hw::Region` encodes this table; `Region::of(address)` returns `None` for the holes.

### Region aliases worth remembering

* `0x03007FF0`–`0x03007FFF` — BIOS-reserved IWRAM: interrupt handler pointer, `SoftReset`
  flag area, and the halt state.
* `0x02000000`–`0x0203FFFF` — the game copies hot code here.
* `0x08000000`–`0x080000BF` — cartridge header (see `ROM.md`).

---

## 2. Video (PPU)

| Register | Address | Purpose |
| --- | --- | --- |
| `DISPCNT` | `0x04000000` | Mode, layer enables, sprite mapping, windows, forcing blank |
| `DISPSTAT` | `0x04000004` | VBlank/HBlank/VCount IRQ enables + status, VCount setting |
| `VCOUNT` | `0x04000006` | Current scanline (0–227) |
| `BG0CNT`…`BG3CNT` | `0x04000008`… | Priority, char/map base, size, affine, mosaic |
| `BG0HOFS`…`BG3VOFS` | `0x04000010`… | Scroll |
| `BG2PA`…`BG3PD` | `0x04000020`… | Affine parameters |
| `WIN0H/WIN1H/WIN0V/WIN1V` | `0x04000040`… | Window rectangles |
| `WININ/WINOUT` | `0x04000048`, `0x0400004A` | Per-window layer enables |
| `MOSAIC` | `0x0400004C` | Block size |
| `BLDCNT/BLDALPHA/BLDY` | `0x04000050`… | Alpha blending and brightness |
| `TM0CNT_L`… | see timers | — |

**Modes.** 0–2 are tiled (up to four text/affine backgrounds), 3–5 are bitmap. Mode 0 with
16-colour tiles is the cheapest path and by far the most used by the game; modes 1 and 2
add affine layers.

**Timing.** A scanline is 1232 cycles, 228 lines per frame (160 visible + 68 VBlank), i.e.
280 896 cycles per frame at 59.7275 Hz. Many games synchronise to `HBlank` interrupts, so a
PPU that only renders whole frames is *not* sufficient: the runtime has to step the video
state per scanline and raise the IRQ at the right cycle.

**OAM.** 128 sprites, 4 bytes of attributes + 2×16-bit affine parameters. Sprite dimensions
come from `DISPCNT` and can be double-sized; sprite-to-tile mapping depends on the 1D/2D
flag.

**VRAM banking.** In modes 0–2 the 64 KiB used by tile data is split per background; modes
3–5 map the frame buffer directly over the same address space. The runtime must invalidate
or re-map accordingly when `DISPCNT` changes.

---

## 3. Interrupts

| Register | Address | Purpose |
| --- | --- | --- |
| `IE` | `0x04000200` | Enable mask |
| `IF` | `0x04000202` | Request flags (write 1 to acknowledge) |
| `IME` | `0x04000208` | Master enable |
| `0x03007FFC` | IWRAM | Pointer the BIOS IRQ dispatcher jumps to |

Sources: VBlank, HBlank, VCount, timer 0–3, serial, DMA 0–3, keypad, cartridge IRQ.

The BIOS IRQ stub saves `r0–r3`, `r12`, `lr`, reads `IE & IF`, and (after the `bios_irq`
offset word) branches to the RAM handler. A recompiled game that installs a handler at
`0x03007FFC` therefore needs the runtime to model the dispatcher faithfully — jumping to the
right address with the right `SPSR`/mode is what makes `Halt`/`IntrWait` work. An interrupt is
taken only when `IME` is set, `IE & IF` is non-zero **and** the `CPSR.I` mask is clear; the
masked case is a real state games enter around critical sections.

---

## 4. DMA

| Channel | Registers | Notes |
| --- | --- | --- |
| 0–1 | `0x040000B0`…, `0x040000BC`… | Internal memory only, 27-bit addresses |
| 2 | `0x040000C8`… | Can read cartridge ROM, 28-bit |
| 3 | `0x040000D4`… | 32-bit transfers, can drive sound FIFO |

Registers: source, destination, word count, control (`DMAxCNT`: dest control, source
control, repeat, transfer size, game pak DRQ, start timing, IRQ, enable). Start timing:
immediate, VBlank, HBlank, or special (channel-dependent). Repeat+VBlank is the classic
"copy each frame" pattern.

Channel 1 and 2 have the audio FIFO request bit; the mixer in the game feeds FIFO A/B and
`DMAxCNT` timing determines the sample rate. Getting this wrong makes music play at the
wrong pitch, not crash — hard to notice, so it must be tested.

---

## 5. Timers

`TM0CNT_L` at `0x04000100`, four channels of 4 registers each: reload/value, control
(prescaler 1/64/256/1024, cascade, IRQ, enable). Timers 3 can be cascaded. The game uses
timer 0/1 for the sound engine and for the RNG, and the RTC library uses busy loops.

---

## 6. Sound

* Two 8-bit DACs (left/right) mixed from four PSG channels and two "direct sound" DMA
  FIFOs (A/B).
* `SOUNDCNT_L` (`0x04000080`) — PSG volume and channel enables.
* `SOUNDCNT_H` (`0x04000082`) — DMA sound volume, panning, timer selects, FIFO reset.
* `SOUNDCNT_X` (`0x04000084`) — master enable and PSG status.
* `SOUNDBIAS` (`0x04000088`) — output bias **and the sample rate**: bits 0–9 are the bias,
  bits 14–15 select one of three refresh rates (~32.768 kHz, ~65.536 kHz, ~131.072 kHz).

Emerald's sound engine (MP2K) is *game code*: it gets recompiled, and it produces 8-bit
samples into FIFO A/B at a rate derived from `SOUNDBIAS`. The runtime only has to feed the
DAC at that rate; it must not hardcode 32 768 Hz.

---

## 7. Save media

The cartridge tells us what it has through library signature strings (see `ROM.md`): this
one is **Flash 1 Mbit (128 KiB)**.

| Type | Window | Access |
| --- | --- | --- |
| SRAM 32 KiB | `0x0E000000`–`0x0E007FFF` | Plain 8-bit read/write, no commands |
| Flash 512 Kbit | `0x0E000000`–`0x0E00FFFF` | Command sequence (`FLASH_V` library) |
| Flash 1 Mbit | `0x0E000000`–`0x0E01FFFF` | Command sequence + bank switch (`FLASH1M_V` library) |
| EEPROM | serial port | Bit-banged through `0x04000128` registers |

Flash 1 Mbit commands (all single 8-bit writes): unlock (`0xAA`/`0x55` to
`0x0E005555`/`0x0E002AAA`), then `0x90` read-ID, `0x80` prepare-erase, `0x10` chip-erase,
`0x30` sector erase, `0xF0` reset, and `0xB0`/`0xA0` select-bank/program in the 1 Mbit
variant. Erase and program operations complete instantaneously in the runtime; the state
machine, bank switching and readback of the programmed/erased value are modelled, so the
game's completion polling sees the expected DQ7 value.

---

## 8. Real-time clock (SII protocol)

Emerald's RTC is *not* memory-mapped: it hangs off the GPIO port and is bit-banged by the
`SIIRTC_V` library found at `0x089A579C`.

| Register | Address | Bits |
| --- | --- | --- |
| `GPIO_DATA` | `0x080000C4` | bit 0 `SCK`, bit 1 `SIO`, bit 2 `CS`, bit 3 `IRQ` |
| `GPIO_DIR` | `0x080000C6` | Direction per bit, 1 = output |
| `GPIO_CNT` | `0x080000C8` | 1 = general-purpose I/O enabled, 0 = normal use |

Protocol: enable GPIO, raise `CS`, send a command byte MSB-first on `SIO` clocked by `SCK`,
then read/write 7 bytes of BCD registers (year, month, day, day of week, hour, minute,
second), lower `CS`, disable GPIO. Data bytes are LSB-first. Status register bits expose
power loss (`0x80`) and the 24/12-hour mode (`0x40`).

The clock must be *modelled*, not stubbed: daily events, tides and the *Berry Glitch* repair
all read it, and a fake that returns zeros makes the game behave as if the battery died every
frame.

---

## 9. BIOS and HLE

The real BIOS is 16 KiB and not part of the cartridge. The recompiled game calls it through
the `swi` instruction, so `armerald-rt` implements the subset the game uses:

`SoftReset` (0x00), `RegisterRamReset` (0x01), `Halt` (0x02), `Stop` (0x03),
`IntrWait` (0x04), `VBlankIntrWait` (0x05), `Div` (0x06), `DivArm` (0x07), `Sqrt` (0x08),
`ArcTan`/`ArcTan2` (0x09/0x0A), `CpuSet` (0x0B), `CpuFastSet` (0x0C),
`GetBiosChecksum` (0x0D), `BgAffineSet` (0x0E), `ObjAffineSet` (0x0F), `BitUnPack` (0x10),
`LZ77UnCompWram` (0x11), `LZ77UnCompVram` (0x12), `HuffUnComp` (0x13),
`RLUnCompWram` (0x14), `RLUnCompVram` (0x15), `Diff8bitUnFilterWram` (0x16),
`Diff8bitUnFilterVram` (0x17), `Diff16bitUnFilter` (0x18), `SoundBias` (0x19), and the
sound-driver SWIs as no-ops (0x1A–0x1F).

Two format details matter and were fixed while booting the real image (they match GBATEK,
whose prose is easy to invert):

* **LZ77** flag bytes are consumed **most significant bit first**; a **zero** flag bit means
  one literal byte, a **one** bit means a run of `(first >> 4) + 3` bytes copied from
  `output - (raw12 + 1)`. The displacement is stored biased by one.
* **RL** uses one flag byte per run: bits 0–6 are the length (literal length − 1, run
  length − 3) and bit 7 selects literal (0) or repeated byte (1). The BIOS pads the
  destination to a four-byte boundary with zeroes.
* **BitUnPack** consumes source units from the **least significant** end of each source byte
  (not the most significant end), and adds the info block's offset to non-zero units, or to
  all units when bit 31 of the offset word is set.
* **Huffman** stores `(tree table bytes − 1) / 2` in the byte after the header, then the tree
  table, then the bitstream. Bits are MSB-first; four-bit units are packed into 32-bit words
  low nibble first. The tree nodes are forward offsets with separate left/right terminal
  flags.

`Halt` and `IntrWait` are the ones to implement first: a wrong implementation hangs the
console immediately. On this cartridge, however, the startup path and the main loop do not
use them — they poll a VBlank flag set by the game's own IRQ handler, so the boot acceptance
run measures that handshake instead (see `docs/ROADMAP.md`, M4).
