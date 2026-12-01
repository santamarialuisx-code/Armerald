//! Golden snapshots of the disassembler.
//!
//! The byte blocks are hand-encoded on purpose. The repository must never contain bytes
//! taken from the cartridge, and a synthetic block makes every instruction class visible in
//! the snapshot diff: if an encoding starts decoding differently, the committed text files
//! show exactly which line changed.
//!
//! The expected output lives in `tests/snapshots/*.txt`. Regenerate after an intentional
//! change with:
//!
//! ```text
//! ARMERALD_UPDATE_SNAPSHOTS=1 cargo test -p armerald-arm --test disassembler_snapshots
//! ```
//!
//! Plain files are used instead of a snapshot crate because the available ones pull
//! `tempfile`, which needs `windows-sys` and therefore `dlltool` on a windows-gnu toolchain
//! (see `docs/ARCHITECTURE.md`, "Dependencies and toolchain policy").

use std::path::{Path, PathBuf};

use armerald_arm::{Mode, decode};

/// Decodes `count` instructions from `bytes` and renders one aligned line per instruction.
fn render(mode: Mode, bytes: &[u8], base: u32, count: usize) -> String {
    let mut out = String::new();
    let mut offset = 0usize;
    let mut address = base;

    for _ in 0..count {
        let Some(rest) = bytes.get(offset..) else {
            break;
        };
        let rest = &rest[..rest.len().min(4)];

        match decode(mode, rest, address) {
            Ok(decoded) => {
                out.push_str(&format!("{address:08X}  {}\n", decoded.instruction));
                offset += usize::from(decoded.size);
                address += u32::from(decoded.size);
            }
            Err(error) => {
                out.push_str(&format!("{address:08X}  <{error}>\n"));
                break;
            }
        }
    }

    out
}

/// Packs instruction words into the little-endian bytes a cartridge would hold.
fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// Packs Thumb halfwords into little-endian bytes.
fn halfwords(halfwords: &[u16]) -> Vec<u8> {
    halfwords
        .iter()
        .flat_map(|halfword| halfword.to_le_bytes())
        .collect()
}

fn snapshot_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(name)
}

/// Compares `actual` with the committed snapshot, or rewrites it when updating.
fn assert_snapshot(name: &str, actual: &str) {
    let path = snapshot_path(name);

    if std::env::var_os("ARMERALD_UPDATE_SNAPSHOTS").is_some() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("snapshot directory can be created");
        }
        std::fs::write(&path, actual).expect("snapshot can be written");
        return;
    }

    let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "missing snapshot {}: {error}\nrun with ARMERALD_UPDATE_SNAPSHOTS=1 to create it",
            path.display()
        )
    });

    if expected == actual {
        return;
    }

    let mut report = String::new();
    let mut lines = expected.lines().zip(actual.lines()).enumerate();
    for (index, (want, got)) in lines.by_ref() {
        if want != got {
            report.push_str(&format!(
                "  line {}:\n    - {want}\n    + {got}\n",
                index + 1
            ));
        }
    }
    let expected_lines = expected.lines().count();
    let actual_lines = actual.lines().count();
    if expected_lines != actual_lines {
        report.push_str(&format!(
            "  line count: expected {expected_lines}, got {actual_lines}\n"
        ));
    }

    panic!("snapshot {} changed:\n{report}", path.display());
}

#[test]
fn arm_instruction_classes() {
    let block = words(&[
        0xE3A0_0012, // mov r0, #0x12
        0xE3B0_0001, // movs r0, #1
        0xE080_0101, // add r0, r0, r1, lsl #2
        0xE350_0001, // cmp r0, #1
        0xE000_0091, // mul r0, r1, r0
        0xE081_0293, // umull r0, r1, r3, r2
        0xE102_0091, // swp r0, r1, [r2]
        0xE5B0_1004, // ldr r1, [r0, #4]!
        0xE490_0004, // ldr r0, [r0], #4
        0xE1D1_00B4, // ldrh r0, [r1, #4]
        0xE191_00D2, // ldrsb r0, [r1, r2]
        0xE92D_4FF0, // push {r4-r11, lr}
        0xE8BD_8010, // pop {r4, pc}
        0xE880_0003, // stmia r0, {r0, r1}
        0xE12F_FF1E, // bx lr
        0xE129_F000, // msr cpsr_fc, r0
        0xE10F_0000, // mrs r0, cpsr
        0xEE01_0F10, // mcr p15, 0, r0, c1, c0
        0xED90_0101, // ldc p1, c0, [r0, #4]
        0xEF00_0012, // svc 0x12
        0xEA00_0002, // b +8
        0x0A00_0001, // beq +4
        0xE120_0070, // undefined: bkpt (ARMv5T)
        0xE16F_0F10, // undefined: clz (ARMv5T)
    ]);

    assert_snapshot(
        "arm_instruction_classes.txt",
        &render(Mode::Arm, &block, 0x0800_0204, 24),
    );
}

#[test]
fn thumb_instruction_classes() {
    let block = halfwords(&[
        0x2000, // movs r0, #0
        0x0088, // movs r0, r1, lsl #2
        0x1C88, // adds r0, r1, #2
        0x1E88, // subs r0, r1, #2
        0x4008, // ands r0, r0, r1
        0x4288, // cmp r0, r1
        0x4348, // mul r0, r1, r0
        0x4770, // bx lr
        0xB500, // push {lr}
        0xBD10, // pop {r4, pc}
        0x4804, // ldr r0, [pc, #0x10]
        0x6048, // str r0, [r1, #4]
        0x8808, // ldrh r0, [r1]
        0x9801, // ldr r0, [sp, #4]
        0xA801, // add r0, sp, #4
        0xB208, // sxth r0, r1
        0xB082, // sub sp, #8
        0xC00E, // stmia r0!, {r1, r2, r3}
        0xDF00, // svc 0x0
        0xE000, // b +4
        0xBE00, // undefined: bkpt (ARMv5T)
        0xBA00, // undefined: rev (ARMv5T)
    ]);

    assert_snapshot(
        "thumb_instruction_classes.txt",
        &render(Mode::Thumb, &block, 0x0800_1000, 22),
    );
}

#[test]
fn thumb_bl_pair_is_one_instruction() {
    let block = halfwords(&[
        0xF000, 0xF800, // bl +4
        0x2000, // movs r0, #0
    ]);

    assert_snapshot(
        "thumb_bl_pair.txt",
        &render(Mode::Thumb, &block, 0x0800_2000, 2),
    );
}

#[test]
fn arbitrary_data_decodes_deterministically() {
    // A fixed, non-instruction-looking byte pattern: decoding garbage must stay
    // deterministic and must never panic, because the analyzer will hand over data.
    let mut block = Vec::with_capacity(64);
    let mut state: u32 = 0x1234_5678;
    for _ in 0..16 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        block.extend_from_slice(&state.to_le_bytes());
    }

    assert_snapshot(
        "arbitrary_data.txt",
        &render(Mode::Arm, &block, 0x0830_0000, 16),
    );
}
