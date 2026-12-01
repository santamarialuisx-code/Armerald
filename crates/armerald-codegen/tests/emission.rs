//! Emission tests over synthetic cartridge images.
//!
//! These build a minimal valid GBA image (header, reset branch, a handful of hand-encoded
//! instructions), run the real analyzer on it and inspect the emitted Rust. They are the
//! fast layer that guards the lowering rules; `emerald-gen`'s boot test is the acceptance
//! layer over the real cartridge.

use armerald_analyze::{AnalysisOptions, analyze};
use armerald_codegen::{CodegenOptions, generate};
use armerald_core::Rom;

/// Size of the synthetic image; the loader accepts power-of-two sizes from 32 KiB.
const IMAGE_SIZE: usize = 0x10000;

/// Builds a minimal image: reset branch to `0x08000204`, valid header checksum.
fn image() -> Vec<u8> {
    let mut image = vec![0u8; IMAGE_SIZE];
    image[0..4].copy_from_slice(&0xEA00_007Fu32.to_le_bytes());
    image[0x04..0xA0].fill(0x5A);
    image[0xA0..0xAC].copy_from_slice(b"POKEMON EMER");
    image[0xAC..0xB0].copy_from_slice(b"BPES");
    image[0xB0..0xB2].copy_from_slice(b"01");
    image[0xB2] = 0x96;
    image[0xBD] = complement_check(&image);
    image
}

fn complement_check(image: &[u8]) -> u8 {
    let mut sum: u8 = 0;
    for byte in &image[0xA0..=0xBC] {
        sum = sum.wrapping_sub(*byte);
    }
    sum.wrapping_sub(0x19)
}

fn put_word(image: &mut [u8], address: u32, word: u32) {
    let offset = (address - 0x0800_0000) as usize;
    image[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
}

fn put_halfword(image: &mut [u8], address: u32, halfword: u16) {
    let offset = (address - 0x0800_0000) as usize;
    image[offset..offset + 2].copy_from_slice(&halfword.to_le_bytes());
}

/// Analyses the synthetic image and emits its module.
fn emit(image: &[u8], options: &CodegenOptions) -> armerald_codegen::EmittedModule {
    let rom = Rom::from_bytes(image.to_vec()).expect("synthetic image must load");
    let analysis = analyze(&rom, &AnalysisOptions::default());
    generate(&analysis, &rom, options).expect("synthetic image must emit")
}

#[test]
fn emits_one_function_per_discovered_entry_and_a_dispatcher() {
    let mut image = image();
    // 0x08000204: mov r0, #1; bx lr
    put_word(&mut image, 0x0800_0204, 0xE3A0_0001);
    put_word(&mut image, 0x0800_0208, 0xE12F_FF1E);

    let module = emit(&image, &CodegenOptions::default());
    assert!(module.function_count >= 2, "header branch and entry point");
    assert_eq!(module.block_count, 2);
    for expected in [
        "pub const IS_PLACEHOLDER: bool = false;",
        "pub const ENTRY_ADDRESS: u32 = 0x08000204u32;",
        "pub fn entry(cpu: &mut Cpu) -> Step",
        "pub fn dispatch(cpu: &mut Cpu, target: u32, thumb: bool) -> Step",
        "pub static DISPATCH_BLOCKS:",
        "pub fn f_sub_08000204(cpu: &mut Cpu) -> Step",
    ] {
        assert!(
            module.source.contains(expected),
            "generated module is missing {expected:?}"
        );
    }
    assert!(module.source.contains("cpu.regs[0] = 0x00000001u32;"));
    assert!(module.source.contains("return Ok(());"));
}

#[test]
fn a_direct_call_becomes_a_native_rust_call() {
    let mut image = image();
    // 0x08000204: bl 0x08000210; 0x08000208: bx lr; 0x08000210: bx lr
    put_word(&mut image, 0x0800_0204, 0xEB00_0001);
    put_word(&mut image, 0x0800_0208, 0xE12F_FF1E);
    put_word(&mut image, 0x0800_0210, 0xE12F_FF1E);

    let module = emit(&image, &CodegenOptions::default());
    assert!(module.source.contains("pub fn f_sub_08000210"));
    assert!(
        module.source.contains("cpu.regs[14] = 0x08000208u32;"),
        "ARM `bl` stores an even return address"
    );
    assert!(
        module.source.contains("f_sub_08000210(cpu)?;"),
        "the call must be a direct native call, not a dispatch"
    );
}

#[test]
fn thumb_calls_mark_the_return_address_in_the_link_register() {
    let mut image = image();
    // ARM entry jumps to Thumb: 0x08000204 add r0, pc, #1; 0x08000208 bx r0; then Thumb at
    // 0x0800020C: bl 0x08000214; 0x08000210 bx lr; 0x08000214 bx lr.
    put_word(&mut image, 0x0800_0204, 0xE28F_0001);
    put_word(&mut image, 0x0800_0208, 0xE12F_FF10);
    put_halfword(&mut image, 0x0800_020C, 0xF000);
    put_halfword(&mut image, 0x0800_020E, 0xF802);
    put_halfword(&mut image, 0x0800_0210, 0x4770);
    put_halfword(&mut image, 0x0800_0214, 0x4770);

    let module = emit(&image, &CodegenOptions::default());
    for line in module
        .source
        .lines()
        .filter(|line| line.contains("regs[14]"))
    {
        eprintln!("LR: {line}");
    }
    assert!(
        module.source.contains("cpu.regs[14] = 0x08000210u32 | 1;"),
        "Thumb `bl` must mark bit 0 of LR"
    );
    assert!(module.source.contains("f_sub_08000214(cpu)?;"));
}

#[test]
fn pc_relative_literal_loads_fold_to_constants() {
    let mut image = image();
    // 0x08000204: ldr r0, [pc, #0] (loads 0x0800020C); 0x08000208: bx lr; pool at 0x0800020C
    put_word(&mut image, 0x0800_0204, 0xE59F_0000);
    put_word(&mut image, 0x0800_0208, 0xE12F_FF1E);
    put_word(&mut image, 0x0800_020C, 0xDEAD_BEEF);

    let module = emit(&image, &CodegenOptions::default());
    assert_eq!(module.folded_loads, 1);
    assert!(
        module.source.contains("cpu.regs[0] = 0xDEADBEEFu32;"),
        "the literal must be folded"
    );

    let unfolded = emit(
        &image,
        &CodegenOptions {
            fold_static_pools: false,
            ..CodegenOptions::default()
        },
    );
    assert_eq!(unfolded.folded_loads, 0);
    assert!(
        unfolded
            .source
            .contains("cpu.regs[0] = cpu.read32(address);"),
        "without folding the load goes through the bus"
    );
}

#[test]
fn unconditional_code_folds_pc_relative_arithmetic() {
    let mut image = image();
    // 0x08000204: add r0, pc, #0x10; 0x08000208: bx lr
    put_word(&mut image, 0x0800_0204, 0xE28F_0010);
    put_word(&mut image, 0x0800_0208, 0xE12F_FF1E);

    let module = emit(&image, &CodegenOptions::default());
    assert!(
        module
            .source
            .contains("cpu.regs[0] = (0x0800020Cu32).wrapping_add(0x00000010u32);"),
        "pc reads use the pipeline value"
    );
}

#[test]
fn a_conditional_return_keeps_both_control_flow_edges() {
    let mut image = image();
    // 0x08000204: cmp r0, #0; 0x08000208: bxeq lr; 0x0800020C: mov r0, #1; 0x08000210: bx lr
    put_word(&mut image, 0x0800_0204, 0xE350_0000);
    put_word(&mut image, 0x0800_0208, 0x012F_FF1E);
    put_word(&mut image, 0x0800_020C, 0xE3A0_0001);
    put_word(&mut image, 0x0800_0210, 0xE12F_FF1E);

    let module = emit(&image, &CodegenOptions::default());
    let entry = module
        .source
        .split("pub fn f_sub_08000204")
        .nth(1)
        .expect("entry function");
    assert!(
        entry.contains("if cpu.cond(0) {"),
        "the conditional return must guard the return"
    );
    assert!(
        entry.contains("cpu.regs[0] = 0x00000001u32;"),
        "the fall-through path must be emitted"
    );
    assert!(
        entry.matches("return Ok(());").count() >= 2,
        "both return paths must be present"
    );
}

#[test]
fn split_thumb_mov_pc_tables_enter_the_block_dispatcher() {
    // Entry (ARM) switches to a Thumb dispatcher that loads a table entry and does
    // `mov pc, r0`. The table stores even Thumb case addresses, one of them halfword
    // aligned; all of them must be emitted and reachable through DISPATCH_BLOCKS.
    let mut image = image();
    put_word(&mut image, 0x0800_0204, 0xE28F_0001); // add r0, pc, #1
    put_word(&mut image, 0x0800_0208, 0xE12F_FF10); // bx r0
    for (offset, halfword) in [
        0x4905, // ldr r1, [pc, #0x14] -> literal at 0x08000224
        0x0080, // lsls r0, r0, #2
        0x1840, // adds r0, r0, r1
        0x6800, // ldr r0, [r0]
        0x4687, // mov pc, r0
        0x46C0, // padding
    ]
    .into_iter()
    .enumerate()
    {
        put_halfword(&mut image, 0x0800_020C + offset as u32 * 2, halfword);
    }
    put_word(&mut image, 0x0800_0224, 0x0800_022C); // literal: table base
    for (index, target) in [0x0800_0238u32, 0x0800_023E, 0x0800_0244]
        .into_iter()
        .enumerate()
    {
        put_word(&mut image, 0x0800_022C + index as u32 * 4, target);
    }
    for (base, branch) in [
        (0x0800_0238u32, 0xE008u16),
        (0x0800_023E, 0xE005),
        (0x0800_0244, 0xE002),
    ] {
        put_halfword(&mut image, base, 0x18D0); // adds r0, r2, r3
        put_halfword(&mut image, base + 2, 0x7800); // ldrb r0, [r0]
        put_halfword(&mut image, base + 4, branch);
    }
    for offset in 0..3 {
        put_halfword(&mut image, 0x0800_024A + offset * 2, 0x46C0);
    }
    for (offset, halfword) in [0xBC30u16, 0xBC02, 0x4708].into_iter().enumerate() {
        put_halfword(&mut image, 0x0800_0250 + offset as u32 * 2, halfword);
    }

    let module = emit(&image, &CodegenOptions::default());
    for target in [0x0800_0238u32, 0x0800_023E, 0x0800_0244] {
        assert!(
            module.source.contains(&format!("{target:#010X}u32")),
            "dispatch table is missing {target:#010X}"
        );
        assert!(
            module
                .source
                .contains(&format!("pub fn f_sub_{target:08X}")),
            "function for {target:#010X} was not emitted"
        );
    }
}

#[test]
fn emission_is_deterministic() {
    let mut image = image();
    put_word(&mut image, 0x0800_0204, 0xE3A0_0001);
    put_word(&mut image, 0x0800_0208, 0xE12F_FF1E);

    let first = emit(&image, &CodegenOptions::default());
    let second = emit(&image, &CodegenOptions::default());
    assert_eq!(first.source, second.source);
    assert_eq!(first.function_count, second.function_count);
    assert_eq!(first.block_count, second.block_count);
}

#[test]
fn rejects_a_mismatched_cartridge() {
    let mut image = image();
    put_word(&mut image, 0x0800_0204, 0xE12F_FF1E);
    let rom = Rom::from_bytes(image.clone()).expect("image");

    let mut other = image.clone();
    other[0x8000] ^= 0xFF;
    let other_rom = Rom::from_bytes(other).expect("image");
    let analysis = analyze(&other_rom, &AnalysisOptions::default());
    let error = generate(&analysis, &rom, &CodegenOptions::default())
        .expect_err("hash mismatch must be rejected");
    assert!(matches!(
        error,
        armerald_codegen::CodegenError::RomMismatch { .. }
    ));
}

#[test]
fn an_entry_that_does_not_decode_emits_a_fault() {
    let mut image = image();
    image[0x204..0x210].fill(0xFF);
    let module = emit(&image, &CodegenOptions::default());
    assert!(
        module.source.contains("cpu.fault(pc,"),
        "an undecodable entry must fault instead of silently doing nothing"
    );
}
