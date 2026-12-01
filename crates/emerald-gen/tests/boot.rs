//! Acceptance run of milestone M4: recompiled execution from the cartridge entry point
//! through boot and the first vertical-blank-synchronised main-loop iteration.
//!
//! The test **skips with a note** when no dump is available, so CI never needs the
//! copyrighted image. Locally:
//!
//! ```powershell
//! $env:ARMERALD_ROM = "rom/Pokemon - Edicion Esmeralda (Spain).gba"
//! cargo test -p emerald-gen --test boot -- --nocapture
//! ```
//!
//! Why not "until the first BIOS `Halt`": the analysed image contains exactly one
//! Halt-class SWI, in a non-boot routine. This cartridge's startup path and main loop
//! synchronise by **polling** a VBlank flag, so the meaningful, measurable exit condition is
//! the second entry into the game's `WaitForVBlank` routine: by then one VBlank interrupt
//! has been taken and serviced through the game's own handler. `docs/ROADMAP.md` records
//! that finding.
//!
//! What the test proves, in order:
//!
//! 1. `cargo check -p emerald-gen` already compiled the emitted module; this test cannot
//!    link otherwise.
//! 2. Execution starts at the header entry point, runs the startup path (including the
//!    Flash library's stack-copied routine through the interpreter fallback) and reaches
//!    the VBlank wait.
//! 3. At least one interrupt was taken and dispatched through the game's IRQ handler before
//!    the stop, so the run covered a real VBlank frame boundary.
//! 4. Every block that executed is in the generated block table, and no indirect
//!    destination failed.
//! 5. The breakpoint address really holds the expected `push {lr}` encoding in the image,
//!    so the stop is not an artefact of a wrong address.

use armerald_rt::Stop;
use emerald_gen::{
    FOLDED_LOADS, IS_PLACEHOLDER, RECOMPILED_BLOCKS, RECOMPILED_FUNCTIONS, ROM_SHA1, boot_cpu,
    entry, is_recompiled_address, load_cartridge,
};

/// SHA-1 of the dump this milestone was measured against; see `docs/ROM.md`.
const EXPECTED_SHA1: &str = "fe1558a3dcb0360ab558969e09b690888b846dd9";
/// Generous instruction budget; the boot path uses a small fraction of it.
const INSTRUCTION_BUDGET: u64 = 64_000_000;
/// Entry of the game's `WaitForVBlank`, found by following `sub_080003A4`'s call at
/// `0x080004BA` (disassembly of this cartridge; not an address taken from another revision).
const WAIT_FOR_VBLANK: u32 = 0x0800_08AC;

#[test]
fn the_recompiled_cartridge_boots_to_its_first_vblank() {
    if IS_PLACEHOLDER {
        eprintln!(
            "skipping: emerald-gen was built without a cartridge image \
             (set ARMERALD_ROM and rebuild)"
        );
        return;
    }
    assert_eq!(
        ROM_SHA1, EXPECTED_SHA1,
        "this acceptance run expects the Spanish revision documented in docs/ROM.md"
    );

    let rom = load_cartridge()
        .expect("the cartridge image must load")
        .expect("the image was present when emerald-gen was built");
    let mut cpu = boot_cpu(&Default::default())
        .expect("the cartridge image must load")
        .expect("the image must still be present");
    cpu.start_trace();
    cpu.set_budget(INSTRUCTION_BUDGET);
    // Stop on the second entry: the first one blocks until VBlank, so the second proves the
    // first frame's interrupt was taken and serviced.
    cpu.set_breakpoint(WAIT_FOR_VBLANK, 1);

    let stop = entry(&mut cpu).expect_err("the run must end at the breakpoint");
    eprintln!(
        "stop: {stop} after {} blocks / {} instructions (indirect {}, swis {}, interrupts {}, \
         interpreted {})",
        cpu.stats.blocks,
        cpu.stats.instructions,
        cpu.stats.indirect,
        cpu.stats.swis,
        cpu.stats.interrupts,
        cpu.stats.interpreted
    );

    // 4. No block escaped the recompiled set.
    let trace = cpu.trace().expect("tracing was enabled");
    let mut escaped: Vec<u32> = trace
        .unique
        .iter()
        .copied()
        .filter(|address| !is_recompiled_address(*address))
        .collect();
    escaped.sort_unstable();
    assert!(
        escaped.is_empty(),
        "{} executed blocks are not recompiled: {escaped:?}",
        escaped.len()
    );

    // 2 and 5. The stop is the expected VBlank wait, at a real instruction in the image.
    assert!(
        matches!(stop, Stop::Breakpoint { address } if address == WAIT_FOR_VBLANK),
        "expected the VBlank-wait breakpoint, got {stop}"
    );
    let offset = (WAIT_FOR_VBLANK - 0x0800_0000) as usize;
    assert_eq!(
        rom.bytes().get(offset..offset + 2),
        // Little-endian bytes of the Thumb encoding 0xB500 (`push {lr}`).
        Some(&[0x00, 0xB5][..]),
        "the VBlank-wait address does not hold `push {{lr}}`"
    );

    // 3. A VBlank interrupt was actually taken before the second wait.
    assert!(
        cpu.stats.interrupts >= 1,
        "the run stopped before any interrupt was serviced"
    );
    assert_eq!(
        cpu.stats.unresolved, 0,
        "an indirect destination was unresolved"
    );
    assert_eq!(cpu.stats.faults, 0, "a fault ended the run");
    assert!(
        cpu.stats.interpreted > 0,
        "the Flash library's stack-copied routine must exercise the interpreter fallback"
    );

    eprintln!(
        "recompiled module: {} functions, {} blocks, {} instructions, {} folded loads",
        RECOMPILED_FUNCTIONS, RECOMPILED_BLOCKS, cpu.stats.instructions, FOLDED_LOADS
    );
    eprintln!(
        "boot trace: {} unique blocks, {} BIOS calls, {} interrupts, {} interpreted \
         instructions ({} fallback calls)",
        trace.unique.len(),
        cpu.stats.swis,
        cpu.stats.interrupts,
        cpu.stats.interpreted,
        cpu.stats.interpreter_calls
    );
}
