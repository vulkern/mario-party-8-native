use std::fs;
use std::path::PathBuf;
use std::process::Command;

use wii_ppc_rust::{
    Error, translate, translate_dol, translate_dol_all_text, translate_dol_all_text_linked_text,
    translate_dol_linked_text,
};

const BASE: u32 = 0x8000_4000;

fn encode(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

fn d(opcode: u32, rt: u32, ra: u32, immediate: i16) -> u32 {
    opcode << 26 | rt << 21 | ra << 16 | u32::from(immediate as u16)
}

fn spr(extended: u32, reg: u32, number: u32) -> u32 {
    (31 << 26) | (reg << 21) | ((number & 31) << 16) | ((number >> 5) << 11) | (extended << 1)
}

fn x(extended: u32, reg: u32, base: u32, index: u32) -> u32 {
    (31 << 26) | (reg << 21) | (base << 16) | (index << 11) | (extended << 1)
}

fn rotate(opcode: u32, source: u32, dest: u32, shift: u32, begin: u32, end: u32) -> u32 {
    opcode << 26 | source << 21 | dest << 16 | shift << 11 | begin << 6 | end << 1
}

#[test]
fn rejects_partial_inputs_and_unsupported_instructions() {
    assert_eq!(translate(&[], BASE), Err(Error::Empty));
    assert_eq!(translate(&[0; 5], BASE), Err(Error::PartialInstruction(5)));
    assert_eq!(
        translate(&[0; 4], BASE + 2),
        Err(Error::UnalignedBase(BASE + 2))
    );
    assert_eq!(
        translate(&[0; 8], u32::MAX - 3),
        Err(Error::AddressOverflow)
    );

    for word in [
        d(37, 1, 0, -4),
        d(33, 1, 1, 4),
        x(55, 1, 1, 2),
        x(183, 1, 0, 2),
        x(567, 1, 0, 2),
        x(23, 1, 2, 3) | 1,
        spr(371, 3, 285),
        d(46, 28, 31, 8),
    ] {
        assert_eq!(
            translate(&encode(&[word]), BASE),
            Err(Error::Unsupported {
                address: BASE,
                word
            })
        );
    }
    let invalid = 0x4400_0000;
    let instructions = encode(&[d(14, 3, 0, 1), invalid]);
    assert_eq!(
        translate(&instructions, BASE),
        Err(Error::Unsupported {
            address: BASE + 4,
            word: invalid
        }),
    );
}

#[test]
fn all_text_includes_unreferenced_regions_and_excludes_data() {
    let mut image = vec![0; 0x100];
    for (offset, value) in [
        (0, 0x100),
        (4, 0x108),
        (0x1c, 0x10c),
        (0x48, BASE + 0x1000),
        (0x4c, BASE),
        (0x64, BASE + 0x2000),
        (0x90, 8),
        (0x94, 4),
        (0xac, 4),
        (0xe0, BASE),
    ] {
        image[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    image.extend(encode(&[
        0x4400_0000,
        0x4e80_0020,
        0x4e80_0420,
        d(14, 3, 0, 7),
    ]));
    let dol = mp8_disc::loader::Dol::parse(&image).unwrap();
    let reachable = translate_dol(&dol, &[]).unwrap();
    assert!(!reachable.contains("0x80005000 =>"));
    let whole = translate_dol_all_text(&dol, &[]).unwrap();
    assert!(whole.find("0x80004000 =>").unwrap() < whole.find("0x80005000 =>").unwrap());
    assert!(whole.contains("0x80005004 =>"));
    assert!(whole.contains("word: 0x44000000"));
    assert!(!whole.contains("0x80006000 =>"));
    assert_eq!(
        translate_dol_all_text(&dol, &[BASE + 0x2000]),
        Err(Error::RootOutsideText(BASE + 0x2000))
    );

    image[0x90..0x94].copy_from_slice(&7u32.to_be_bytes());
    let dol = mp8_disc::loader::Dol::parse(&image).unwrap();
    assert_eq!(
        translate_dol_all_text(&dol, &[]),
        Err(Error::InvalidTextSection(BASE + 0x1000))
    );
    image[0x90..0x94].copy_from_slice(&8u32.to_be_bytes());
    image[0x48..0x4c].copy_from_slice(&BASE.to_be_bytes());
    let dol = mp8_disc::loader::Dol::parse(&image).unwrap();
    assert_eq!(
        translate_dol_all_text(&dol, &[]),
        Err(Error::OverlappingText(BASE))
    );
}

#[test]
fn linked_code_runs_only_if_it_matches_guest_instruction_memory() {
    let path = std::env::temp_dir().join(format!(
        "wii-ppc-linked-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::create_dir(&path).unwrap();
    let fixture = Fixture(path);
    let mut image = vec![0; 0x100];
    for (offset, value) in [
        (0, 0x100),
        (0x48, BASE),
        (0x90, 24),
        (0xd8, 0xc000_6000),
        (0xdc, 4),
        (0xe0, BASE),
    ] {
        image[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    image.extend(encode(&[
        0x4800_1001, // bl to the linked section
        d(14, 3, 3, 1),
        0x4800_1000, // branch to linked text including an unsupported opcode
        0x4e80_0020, // otherwise unreachable DOL return thunk called from the linked section
        d(14, 6, 0, 77), // unrelated DOL callback with no direct callers
        0x4e80_0020,
    ]));
    let dol = mp8_disc::loader::Dol::parse(&image).unwrap();
    let section = encode(&[d(14, 3, 0, 41), 0x4bff_f008, 0x4400_0000]);
    let base = BASE + 0x1000;
    for (address, expected) in [
        (BASE, Error::OverlappingLinkedText(BASE)),
        (0x8000_6000, Error::OverlappingLinkedText(0x8000_6000)),
        (0xcc00_5000, Error::InvalidLinkedText(0xcc00_5000)),
        (base + 2, Error::InvalidLinkedText(base + 2)),
    ] {
        assert_eq!(
            translate_dol_linked_text(&dol, &[], &[(address, &section)]),
            Err(expected)
        );
        assert_eq!(
            translate_dol_all_text_linked_text(&dol, &[], &[(address, &section)]),
            Err(expected)
        );
    }
    let alternate = encode(&[d(14, 3, 0, 73), 0x4bff_f008]);
    let generated = translate_dol_linked_text(
        &dol,
        &[],
        &[
            (base, &section),
            (base, &alternate),
            (base + 4, &section[4..]),
        ],
    )
    .unwrap();
    let reordered = translate_dol_linked_text(
        &dol,
        &[],
        &[
            (base + 4, &section[4..]),
            (base, &alternate),
            (base, &section),
        ],
    )
    .unwrap();
    assert_eq!(generated, reordered);
    assert!(!generated.contains("0x80004010 =>"));
    fs::write(fixture.0.join("generated.rs"), generated).unwrap();

    let dol_path = fixture.0.join("test.dol");
    let linked_path = fixture.0.join("linked.bin");
    let alternate_path = fixture.0.join("alternate.bin");
    let all_text_path = fixture.0.join("all_text.rs");
    fs::write(&dol_path, &image).unwrap();
    fs::write(&linked_path, &section).unwrap();
    fs::write(&alternate_path, &alternate).unwrap();
    let translation = Command::new(env!("CARGO_BIN_EXE_wii-ppc-rust"))
        .arg("--dol-all-text-linked-text")
        .arg(dol_path)
        .arg(&all_text_path)
        .args(["--section", "80005000"])
        .arg(&linked_path)
        .args(["--section", "80005000"])
        .arg(alternate_path)
        .args(["--section", "80003000"])
        .arg(linked_path)
        .output()
        .unwrap();
    assert!(
        translation.status.success(),
        "{}",
        String::from_utf8_lossy(&translation.stderr)
    );
    let all_text = fs::read_to_string(all_text_path).unwrap();
    assert_eq!(
        all_text,
        translate_dol_all_text_linked_text(
            &dol,
            &[],
            &[(base, &section), (base, &alternate), (BASE - 0x1000, &section)]
        )
        .unwrap()
    );
    assert!(all_text.contains("0x80004010 =>"));

    let harness = fixture.0.join("harness.rs");
    fs::write(
        &harness,
        r#"
mod generated;
mod all_text;
use generated::{Bus, Exit, State, run_with_bus_remaining};

struct Memory([u32; 3]);
impl Bus for Memory {
    fn read(&mut self, address: u32, width: u8) -> Option<u32> {
        (width == 4).then_some(())?;
        self.0.get((address.checked_sub(0x8000_5000)? / 4) as usize).copied()
    }
    fn write(&mut self, _: u32, _: u8, _: u32) -> bool { false }
}
fn main() {
    let initial = || State { pc: 0x8000_4000, ..State::default() };
    let mut state = initial();
    let mut memory = Memory([0x3860_0029, 0x4bff_f008, 0x4400_0000]);
    let mut budget = 7;
    assert_eq!(run_with_bus_remaining(&mut state, &mut memory, &mut budget),
        Exit::Unsupported { pc: 0x8000_5008, word: 0x4400_0000 });
    assert_eq!((state.r[3], budget), (42, 1));

    let mut state = initial();
    memory.0[0] = 0x3860_0049;
    budget = 7;
    assert_eq!(run_with_bus_remaining(&mut state, &mut memory, &mut budget),
        Exit::Unsupported { pc: 0x8000_5008, word: 0x4400_0000 });
    assert_eq!((state.r[3], budget), (74, 1));

    let mut state = initial();
    memory.0[0] = 0x3860_0028;
    budget = 7;
    assert_eq!(run_with_bus_remaining(&mut state, &mut memory, &mut budget),
        Exit::StaleLinkedText(0x8000_5000));
    assert_eq!((state.r[3], budget), (0, 6));

    let mut state = all_text::State { pc: 0x80004010, ..Default::default() };
    state.lr = 0x80006000;
    assert_eq!(all_text::run(&mut state, &mut [], 0, 2), all_text::Exit::Outside(0x80006000));
    assert_eq!(state.r[6], 77);

    let mut state = all_text::State { pc: 0x80005000, ..Default::default() };
    let mut bus = 0x3860_0049u32.to_be_bytes();
    assert_eq!(all_text::run(&mut state, &mut bus, 0x80005000, 1), all_text::Exit::Budget);
    assert_eq!(state.r[3], 73);
    state.pc = 0x80005000;
    bus[3] ^= 1;
    assert_eq!(all_text::run(&mut state, &mut bus, 0x80005000, 1), all_text::Exit::StaleLinkedText(0x80005000));
}
"#,
    )
    .unwrap();
    let executable = fixture
        .0
        .join(format!("harness{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let build = Command::new(rustc)
        .args(["--edition", "2024", "-D", "warnings"])
        .arg(harness)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let execution = Command::new(executable).output().unwrap();
    assert!(
        execution.status.success(),
        "{}",
        String::from_utf8_lossy(&execution.stderr)
    );
}

#[test]
fn generated_rust_executes_a_synthetic_region() {
    let words = [
        d(14, 3, 0, -1),                                    // li r3,-1
        d(11, 8, 3, 1),                                     // cmpwi cr2,r3,1
        d(16, 12, 8, 8),                                    // blt cr2,+8
        d(14, 3, 0, 99),                                    // skipped
        d(14, 3, 3, 2),                                     // addi r3,r3,2
        d(36, 3, 4, 4),                                     // stw r3,4(r4)
        d(34, 5, 4, 7),                                     // lbz r5,7(r4)
        d(16, 16, 0, -12) & !3,                             // bdnz -12
        (18 << 26) | 16 | 1,                                // bl +16
        d(14, 6, 3, 2),                                     // addi r6,r3,2
        (18 << 26) | 128,                                   // b +128, outside the region
        d(24, 0, 0, 0),                                     // nop
        d(28, 3, 3, 1),                                     // andi. r3,r3,1
        0x4e80_0020,                                        // blr
        d(37, 1, 1, -4),                                    // stwu r1,-4(r1), save the old SP
        d(43, 7, 4, 2),                                     // lhau r7,2(r4)
        d(45, 7, 4, 2),                                     // sthu r7,2(r4)
        (18 << 26) | 0x64, // leave the memory test at its original boundary
        spr(467, 8, 9),    // mtctr r8
        0x4e80_0421,       // bctrl
        (31 << 26) | (7 << 21) | (0x81 << 12) | (144 << 1), // mtcrf
        (31 << 26) | (10 << 21) | (19 << 1), // mfcr r10
        (18 << 26) | 0x50, // b outside
        spr(339, 9, 8),    // mflr r9
        0x4e80_0020,       // blr
        rotate(20, 11, 12, 8, 24, 7), // rlwimi with a wrapped mask
        rotate(23, 11, 13, 14, 0, 31) | 1, // rlwnm.
        (19 << 26) | (12 << 21) | (16 << 1) | 1, // bclrl, condition false
    ];
    let path = std::env::temp_dir().join(format!(
        "wii-ppc-generated-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::create_dir(&path).unwrap();
    let fixture = Fixture(path);
    let rust = fixture.0.join("generated.rs");
    let harness = fixture.0.join("harness.rs");
    fs::write(
        fixture.0.join("devices.rs"),
        translate(
            &encode(&[
                (31 << 26) | (3 << 21) | (83 << 1),              // mfmsr r3
                (31 << 26) | (5 << 21) | (146 << 1),             // mtmsr r5
                d(36, 3, 6, 0),                                  // skipped by interrupt entry
                d(44, 5, 6, 2),                                  // sth r5,2(r6)
                d(42, 7, 6, 4),                                  // lha r7,4(r6)
                spr(467, 5, 920),                                // mtspr HID2,r5
                spr(339, 8, 920),                                // mfspr r8,HID2
                spr(339, 9, 921),                                // unmodeled read
                (31 << 26) | (6 << 16) | (5 << 11) | (278 << 1), // dcbt r6,r5
                (31 << 26) | (6 << 16) | (54 << 1),              // dcbst r6,r0
                0x7c00_04ac,                                     // sync
                0x4c00_012c,                                     // isync
                0x7c00_06ac,                                     // eieio
                (4 << 26) | (6 << 16) | (1 << 11) | (1014 << 1), // dcbz_l r6,r1
                spr(467, 10, 285),                               // mttbu r10
                spr(467, 11, 284),                               // mttbl r11
                spr(371, 12, 269),                               // mftbu r12
                spr(371, 13, 268),                               // mftb r13
                spr(339, 14, 268),                               // mfspr r14,TBL
                x(86, 0, 6, 1),                                  // dcbf
                x(246, 0, 6, 1),                                 // dcbtst
                x(470, 0, 6, 1),                                 // dcbi
                x(758, 0, 6, 1),                                 // dcba
                x(982, 0, 6, 1),                                 // icbi
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();

    fs::write(
        fixture.0.join("floats.rs"),
        translate(
            &encode(&[
                d(56, 0, 4, 0), // psq_l f0,0(r4),0,0
                d(61, 0, 4, 8), // psq_stu f0,8(r4),0,0
                (4 << 26) | (1 << 21) | (4 << 16) | (5 << 11) | (1 << 10) | (1 << 7) | (38 << 1),
                d(60, 1, 4, 0x1ffd),         // psq_st f1,-3(r4),0,1
                d(50, 2, 4, 4),              // lfd f2,4(r4)
                d(55, 2, 4, 12),             // stfdu f2,12(r4)
                d(56, 3, 4, 0x3000),         // invalid type from GQR3
                4 << 26 | 3 << 21 | 72 << 1, // ps_mr f3, f0
                4 << 26 | 3 << 21 | 3 << 16 | 1 << 11 | 592 << 1, // ps_merge10 f3, f3, f1
                4 << 26 | 3 << 21 | 3 << 11 | 40 << 1, // ps_neg f3, f3
                63 << 26 | 2 << 21 | 3 << 11 | 72 << 1, // fmr f2, f3
                63 << 26 | 0xc7 << 17 | 4 << 11 | 711 << 1 | 1, // mtfsf. 0xc7, f4
                63 << 26 | 3 << 21 | 38 << 1, // mtfsb1 OX
                63 << 26 | 70 << 1,          // mtfsb0 FX
                63 << 26 | 3 << 21 | 38 << 1, // mtfsb1 on the already-set OX
                63 << 26 | 5 << 21 | 583 << 1 | 1, // mffs. f5
                63 << 26 | 3 << 23 | 1 << 18 | 64 << 1, // mcrfs cr3, field 1
                63 << 26 | 7 << 23 | 5 << 12 | 134 << 1, // mtfsfi field 7, 5
                63 << 26 | 6 << 21 | 5 << 11 | 72 << 1 | 1, // fmr. f6, f5
                19 << 26 | 7 << 23,          // mcrf cr7, cr0
                19 << 26 | 3 << 21 | 3 << 16 | 3 << 11 | 193 << 1, // crxor 3, 3, 3
                19 << 26 | 31 << 16 | 31 << 11 | 289 << 1, // creqv 0, 31, 31
                19 << 26 | 31 << 21 | 31 << 16 | 129 << 1, // crandc 31, 31, 0
                x(23, 8, 0, 9),              // lwzx r8,0,r9
                x(375, 11, 10, 12),          // lhaux r11,r10,r12
                x(247, 8, 10, 13),           // stbux r8,r10,r13
                x(534, 14, 0, 9),            // lwbrx r14,0,r9
                x(918, 8, 10, 13),           // sthbrx r8,r10,r13
                x(790, 16, 10, 13),          // lhbrx r16,r10,r13
                x(631, 9, 17, 12),           // lfdux f9,r17,r12
                x(983, 9, 17, 18),           // stfiwx f9,r17,r18
                x(535, 10, 17, 18),          // lfsx f10,r17,r18
                x(759, 9, 17, 19),           // stfdux f9,r17,r19
                x(55, 8, 17, 20),            // lwzux r8,r17,r20
                x(0, 8, 11, 8),              // cmpw cr2,r11,r8
                x(32, 12, 11, 8),            // cmplw cr3,r11,r8
                x(60, 8, 7, 11) | 1,         // andc. r7,r8,r11
                d(13, 21, 0, -1),            // addic. r21,r0,-1
                d(8, 22, 8, 0),              // subfic r22,r8,0
                d(8, 23, 8, -1),             // subfic r23,r8,-1
                d(7, 24, 0, -2),             // mulli r24,r0,-2
                spr(467, 20, 1),             // mtxer r20
                x(10, 21, 25, 26),           // addc r21,r25,r26
                x(138, 22, 21, 26),          // adde r22,r21,r26
                x(266 | 512, 23, 27, 26) | 1, // addo. r23,r27,r26
                spr(339, 28, 1),             // mfxer r28
                x(8 | 512, 24, 26, 21) | 1,  // subfco. r24,r26,r21
                spr(339, 29, 1),             // mfxer r29
                x(512, 8, 0, 0),             // mcrxr cr2
                spr(339, 30, 1),             // mfxer r30
                x(24, 4, 7, 6),              // slw r7,r4,r6
                x(536, 4, 8, 31),            // srw r8,r4,r31
                x(792, 3, 9, 6),             // sraw r9,r3,r6
                x(824, 3, 10, 1) | 1,        // srawi. r10,r3,1
                x(824, 4, 11, 1) | 1,        // srawi. r11,r4,1
                x(26, 7, 12, 0),             // cntlzw r12,r7
                x(954, 24, 13, 0),           // extsb r13,r24
                x(922, 27, 14, 0),           // extsh r14,r27
                d(47, 30, 4, 4),             // stmw r30,4(r4)
                d(46, 30, 4, 12),            // lmw r30,12(r4)
                x(235 | 512, 24, 20, 21) | 1, // mullwo. r24,r20,r21
                x(75, 25, 20, 22),           // mulhw r25,r20,r22
                x(11, 26, 20, 22),           // mulhwu r26,r20,r22
                x(491 | 512, 27, 20, 21),    // divwo r27,r20,r21
                x(459 | 512, 28, 20, 23),    // divwuo r28,r20,r23
                x(459 | 512, 29, 20, 22) | 1, // divwuo. r29,r20,r22
                0x4400_0002,                 // sc, resume after the installed handler
                d(14, 3, 0, 12),             // addi r3,0,12
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();

    let linked = fixture.0.join("linked.rs");
    let multiply = |opcode: u32, operation: u32| {
        opcode << 26 | 3 << 21 | 1 << 16 | 2 << 6 | operation << 1 | 1
    };
    fs::write(
        fixture.0.join("products.rs"),
        translate(
            &encode(&[
                multiply(63, 25),                                     // fmul. f3,f1,f2
                multiply(59, 25),                                     // fmuls. f3,f1,f2
                multiply(4, 25),                                      // ps_mul. f3,f1,f2
                multiply(4, 12),                                      // ps_muls0. f3,f1,f2
                multiply(4, 13),                                      // ps_muls1. f3,f1,f2
                63 << 26 | 3 << 21 | 1 << 16 | 2 << 11 | 18 << 1 | 1, // fdiv.
                59 << 26 | 3 << 21 | 1 << 16 | 2 << 11 | 18 << 1 | 1, // fdivs.
                4 << 26 | 3 << 21 | 1 << 16 | 2 << 11 | 18 << 1 | 1,  // ps_div.
                59 << 26 | 3 << 21 | 1 << 16 | 2 << 11 | 20 << 1,     // fsubs
                63 << 26 | 3 << 21 | 1 << 16 | 2 << 11 | 21 << 1,     // fadd
                4 << 26 | 3 << 21 | 1 << 16 | 2 << 11 | 20 << 1,      // ps_sub
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();
    let fused = |opcode: u32, operation: u32| {
        opcode << 26 | 3 << 21 | 1 << 16 | 4 << 11 | 2 << 6 | operation << 1 | 1
    };
    fs::write(
        fixture.0.join("fused.rs"),
        translate(
            &encode(&[
                0xec20_083a, // Resort fmadds f1,f0,f0,f1.
                fused(59, 29),
                fused(63, 29),
                fused(59, 28),
                fused(63, 28),
                fused(59, 30),
                fused(63, 30),
                fused(59, 31),
                fused(63, 31),
                fused(4, 28),
                fused(4, 29),
                fused(4, 30),
                fused(4, 31),
                fused(4, 14),
                fused(4, 15),
                fused(4, 29) & !(31 << 21) | 2 << 21, // destination aliases multiplier
                0x4e80_0020,
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();
    let compare = |opcode: u32, field: u32, operation: u32| {
        opcode << 26 | field << 23 | 1 << 16 | (operation << 1)
    };
    fs::write(
        fixture.0.join("estimates.rs"),
        translate(
            &encode(&[
                0xfc00_0834, // Wii Sports Resort frsqrte f0,f1.
                0xfc40_0835, // frsqrte. f2,f1.
                0x1040_0835, // ps_rsqrte. f2,f1.
                0xec00_3830, // Wii Sports Resort fres f0,f7.
                0xec40_3831, // fres. f2,f7.
                0x1040_3831, // ps_res. f2,f7.
                0x4e80_0020,
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        fixture.0.join("paired_sums.rs"),
        translate(
            &encode(&[
                0x1084_28d4, // Resort ps_sum0 f4,f4,f3,f5.
                0x1041_10d7, // ps_sum1. f2,f1,f3,f2.
                0x4e80_0020,
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        fixture.0.join("comparisons.rs"),
        translate(
            &encode(&[
                compare(63, 2, 32),                         // fcmpo cr2,f1,f0
                compare(63, 6, 0),                          // fcmpu cr6,f1,f0
                compare(4, 4, 64),                          // ps_cmpu1 cr4,f1,f0
                compare(4, 0, 96),                          // ps_cmpo1 cr0,f1,f0
                63 << 26 | 2 << 21 | 1 << 11 | 14 << 1,     // fctiw f2,f1
                63 << 26 | 2 << 21 | 1 << 11 | 15 << 1 | 1, // fctiwz. f2,f1
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        fixture.0.join("rounding.rs"),
        translate(
            &encode(&[
                63 << 26 | 2 << 21 | 1 << 11 | 12 << 1 | 1, // frsp. f2,f1
                0xfc00_0818,                                // frsp f0,f1
            ]),
            BASE,
        )
        .unwrap(),
    )
    .unwrap();
    let linked_dol = fixture.0.join("linked.dol");
    let mut image = vec![0u8; 0x100];
    for (field, value) in [
        (0x00, 0x100u32),
        (0x04, 0x10c),
        (0x08, 0x118),
        (0x0c, 0x124),
        (0x10, 0x160),
        (0x48, BASE),
        (0x4c, BASE + 0x1000),
        (0x50, BASE + 0x2000),
        (0x54, BASE + 0x3000),
        (0x58, BASE + 0x4000),
        (0x90, 12),
        (0x94, 12),
        (0x98, 12),
        (0x9c, 60),
        (0xa0, 4),
        (0xe0, BASE),
    ] {
        image[field..field + 4].copy_from_slice(&value.to_be_bytes());
    }
    image.extend_from_slice(&encode(&[
        (18 << 26) | 0x1001, // bl to the second text section on another page
        0x4400_0000,         // reserved encoding, stop without executing later bytes
        0x4e80_0420,         // bctr, reachable through an explicit root
        d(14, 3, 0, 7),
        0x4e80_0020, // blr
        d(14, 3, 0, 11),
        0x4c00_0064,                       // rfi
        31 << 26 | (5 << 21) | (146 << 1), // mtmsr r5
        d(14, 4, 0, 5),                    // continue after mtmsr
        d(15, 7, 0, 0x8000u16 as i16),     // lis r7,0x8000
        x(444, 3, 31, 3),                  // an independent mr can separate the halves
        d(15, 6, 0, 0x8000u16 as i16),
        d(15, 5, 0, 0x8000u16 as i16),
        d(15, 4, 0, 0x8000u16 as i16),
        d(36, 31, 1, 12),
        d(15, 31, 0, 0x8029u16 as i16),
        x(11, 11, 0, 5),   // mulhwu r11,r0,r5
        x(266, 10, 10, 5), // add r10,r10,r5
        d(36, 30, 1, 8),
        d(14, 31, 31, -0xf60),
        d(15, 30, 0, 0x8023u16 as i16),
        d(36, 0, 1, 0x14),
        d(14, 7, 7, 0x6004), // materialize the callback pointer
        0x4e80_0020,         // blr
        0x4400_0000,         // An additional page containing only an unsupported arm.
    ]));
    fs::write(&linked_dol, image).unwrap();
    let compiler = env!("CARGO_BIN_EXE_wii-ppc-rust");
    let invalid = Command::new(compiler)
        .arg("--dol-entry")
        .arg(&linked_dol)
        .arg(&linked)
        .arg("80004080")
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(!linked.exists());
    let link = Command::new(compiler)
        .arg("--dol-entry")
        .arg(&linked_dol)
        .arg(&linked)
        .args(["80004008", "80005008", "80006000", "80007000", "80008000"])
        .output()
        .unwrap();
    assert!(
        link.status.success(),
        "{}",
        String::from_utf8_lossy(&link.stderr)
    );

    let budget_words: Vec<_> = (0..80)
        .map(|index| d(36, 3, 0, 0x200 + 4 * index))
        .collect();
    let budget_text = encode(&budget_words);
    let budget_base = BASE + 0xf00;
    let mut budget_image = vec![0; 0x100];
    for (field, value) in [
        (0x00, 0x100),
        (0x48, budget_base),
        (0x90, budget_text.len() as u32),
        (0xe0, budget_base),
    ] {
        budget_image[field..field + 4].copy_from_slice(&value.to_be_bytes());
    }
    budget_image.extend_from_slice(&budget_text);
    let budget_dol = mp8_disc::loader::Dol::parse(&budget_image).unwrap();
    fs::write(
        fixture.0.join("budget.rs"),
        translate_dol(&budget_dol, &[]).unwrap(),
    )
    .unwrap();

    let executable = fixture
        .0
        .join(format!("harness{}", std::env::consts::EXE_SUFFIX));
    let body = encode(&words);
    let mut dol = vec![0; 0x100];
    for (field, value) in [
        (0x00, 0x100),
        (0x1c, 0x100 + body.len() as u32),
        (0x48, BASE),
        (0x64, BASE + 0x1000),
        (0x90, body.len() as u32),
        (0xac, 4),
        (0xe0, BASE),
    ] {
        dol[field..field + 4].copy_from_slice(&value.to_be_bytes());
    }
    dol.extend_from_slice(&body);
    dol.extend_from_slice(&d(14, 3, 0, 1).to_be_bytes());
    let image = fixture.0.join("fixture.dol");
    fs::write(&image, dol).unwrap();

    let rejected = Command::new(compiler)
        .arg("--dol")
        .arg(&image)
        .args(["80005000", "4"])
        .arg(&rust)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(!rust.exists());
    let generated = Command::new(compiler)
        .arg("--dol")
        .arg(&image)
        .arg("entry")
        .arg(body.len().to_string())
        .arg(&rust)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    assert_eq!(
        fs::read_to_string(rust).unwrap(),
        translate(&body, BASE).unwrap()
    );
    fs::write(
        &harness,
        r#"
mod generated;
mod linked;
mod budget;

#[derive(Default)]
struct WiiCodeMap {
    interrupt: bool,
    decrementer: bool,
    saved_pc: Option<u32>,
}

impl linked::Bus for WiiCodeMap {
    fn code_address(&self, pc: u32, relocation_enabled: bool) -> u32 {
        if !relocation_enabled && pc < 0x01800000 { pc | 0x80000000 } else { pc }
    }

    fn external_interrupt_pending(&mut self) -> bool { self.interrupt }
    fn take_decrementer_interrupt(&mut self) -> bool { std::mem::take(&mut self.decrementer) }

    fn read(&mut self, address: u32, bytes: u8) -> Option<u32> {
        match (address & 0x000fffff, bytes) {
            (0x500, 4) => Some(0x7ce002a6 | (26 << 16)), // mfsrr0 r7
            (0x504, 4) => Some(36 << 26 | 7 << 21 | 0x200), // stw r7,0x200(0)
            (0x508, 4) => Some(21 << 26 | 7 << 21 | 8 << 16 | 24 << 6 | 31 << 1 | 1), // rlwinm. r8,r7,0,24,31
            (0x50c, 4) => Some(16 << 26 | 4 << 21 | 2 << 16 | 8), // bne +8
            (0x514, 4) => {
                self.interrupt = false;
                Some(0x4c000064) // rfi
            }
            (0x900, 4) => Some(0x7ce002a6 | (26 << 16)), // mfsrr0 r7
            (0x904, 4) => Some(0x4c000064), // rfi
            _ => None,
        }
    }
    fn write(&mut self, address: u32, bytes: u8, value: u32) -> bool {
        if (address, bytes) != (0x200, 4) { return false; }
        self.saved_pc = Some(value);
        true
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BudgetBus {
    writes: Vec<(u32, u32)>,
    restored: Vec<(u32, u32)>,
    serviced: Vec<usize>,
    polled_after_writes: Vec<usize>,
    external: bool,
    decrementer: bool,
    rejected_store: Option<u32>,
}

impl budget::Bus for BudgetBus {
    fn external_interrupt_pending(&mut self) -> bool {
        self.polled_after_writes.push(self.writes.len());
        self.external
    }
    fn take_decrementer_interrupt(&mut self) -> bool { std::mem::take(&mut self.decrementer) }

    fn read(&mut self, address: u32, bytes: u8) -> Option<u32> {
        assert_eq!(bytes, 4);
        match address {
            0x500 | 0x900 => Some(0x7ce002a6 | (26 << 16)), // mfsrr0 r7
            0x504 => Some(0x90e00600), // stw r7,0x600(0), acknowledge external IRQ
            0x904 => Some(0x90e00604), // stw r7,0x604(0)
            0x508 | 0x908 => Some(0x4c000064), // rfi
            _ => None,
        }
    }

    fn write(&mut self, address: u32, bytes: u8, value: u32) -> bool {
        assert_eq!(bytes, 4);
        if self.rejected_store == Some(address) {
            return false;
        }
        self.writes.push((address, value));
        match address {
            0x220 => self.decrementer = true,
            0x2fc => {
                self.external = true;
                self.decrementer = true;
            }
            0x600 => self.external = false,
            _ => {}
        }
        true
    }

    fn machine_state_changed(&mut self, state: &mut budget::State) {
        self.restored.push((state.pc, state.msr));
    }
}

fn run_budget_fixture(quantum: usize, rejected_store: Option<u32>) -> (budget::State, BudgetBus, budget::Exit, usize) {
    let mut state = budget::State { pc: 0x80004f00, msr: 0x8030, ..Default::default() };
    state.r[3] = 0x12345678;
    let mut bus = BudgetBus { rejected_store, ..BudgetBus::default() };
    let mut used = 0;
    loop {
        if used % 64 == 0 {
            bus.serviced.push(used);
        }
        let granted = quantum.min(64 - used % 64);
        let mut remaining = granted;
        let exit = budget::run_with_bus_remaining(&mut state, &mut bus, &mut remaining);
        used += granted - remaining;
        if exit != budget::Exit::Budget {
            return (state, bus, exit, used);
        }
        assert_eq!(remaining, 0);
        assert!(used < 128);
    }
}

fn budget_checks() {
    let mut one = run_budget_fixture(1, None);
    let mut batched = run_budget_fixture(64, None);
    let one_polls = std::mem::take(&mut one.1.polled_after_writes);
    let batch_polls = std::mem::take(&mut batched.1.polled_after_writes);
    // Each title store or vector acknowledgment changes the write count.
    // At every eligible boundary the poll therefore observes a new count.
    assert_eq!(one_polls, (0..83).collect::<Vec<_>>());
    // The batch has a spare slot and polls once before reporting untranslated PC.
    assert_eq!(batch_polls, (0..84).collect::<Vec<_>>());
    assert_eq!(one, batched);
    let (state, bus, exit, used) = batched;
    assert_eq!(exit, budget::Exit::Outside(0x80005040));
    assert_eq!(used, 89); // 80 title instructions and three 3-instruction handlers.
    assert_eq!(state.pc, 0x80005040);
    assert_eq!(state.srr0, 0x80005000);
    assert_eq!(bus.serviced, [0, 64]);
    assert_eq!(bus.restored, [(0x80004f24, 0x8030), (0x80005000, 0x8030), (0x80005000, 0x8030)]);
    assert_eq!(&bus.writes[8..11], &[(0x220, 0x12345678), (0x604, 0x80004f24), (0x224, 0x12345678)]);
    let boundary = bus.writes.iter().position(|(address, _)| *address == 0x2fc).unwrap();
    assert_eq!(&bus.writes[boundary..boundary + 4], &[
        (0x2fc, 0x12345678), (0x600, 0x80005000), (0x604, 0x80005000), (0x300, 0x12345678),
    ]);

    let one = run_budget_fixture(1, Some(0x250));
    let batched = run_budget_fixture(64, Some(0x250));
    assert_eq!(one, batched);
    assert_eq!(batched.2, budget::Exit::Memory { pc: 0x80004f50, address: 0x250, bytes: 4 });
    assert_eq!(batched.3, 24); // The failing store consumed a compiled budget slot.
    assert_eq!(batched.1.polled_after_writes, (0..22).collect::<Vec<_>>());

    let mut state = budget::State { pc: 0x80004f00, msr: 0x30, ..Default::default() };
    let mut bus = BudgetBus::default();
    let mut remaining = 128;
    assert_eq!(budget::run_with_bus_remaining(&mut state, &mut bus, &mut remaining), budget::Exit::Outside(0x80005040));
    assert_eq!(remaining, 48);
    assert!(bus.polled_after_writes.is_empty()); // EE stays disabled across the page boundary.
    assert!(bus.external && bus.decrementer);

    let mut state = linked::State { pc: 0x80004000, ..Default::default() };
    let mut bus = WiiCodeMap::default();
    let mut remaining = 64;
    assert_eq!(linked::run_with_bus_remaining(&mut state, &mut bus, &mut remaining),
        linked::Exit::Unsupported { pc: 0x80004004, word: 0x44000000 });
    assert_eq!(remaining, 61); // An unsupported static arm uses no slot.

    state.pc = 0x80008000;
    assert_eq!(linked::run_with_bus_remaining(&mut state, &mut bus, &mut remaining),
        linked::Exit::Unsupported { pc: 0x80008000, word: 0x44000000 });
    assert_eq!(remaining, 61);

    // A known instruction with an exhausted budget must not poll devices or
    // enter a pending asynchronous vector before the next call.
    state.pc = 0x80005008;
    state.msr = 0x8030;
    bus.interrupt = true;
    remaining = 0;
    assert_eq!(linked::run_with_bus_remaining(&mut state, &mut bus, &mut remaining), linked::Exit::Budget);
    assert_eq!(state.pc, 0x80005008);
    assert!(bus.interrupt);
}
mod devices;
mod floats;
mod comparisons;
mod products;
mod fused;
mod estimates;
mod paired_sums;
mod rounding;
use generated::{Exit, State, run};

#[derive(Default)]
struct DeviceBus {
    writes: Vec<(u32, u8, u32)>,
    interrupt_checks: u32,
    hid2: u32,
    time_base: [u32; 2],
    maintenance: Vec<devices::Maintenance>,
    zeroed: Vec<(u32, bool)>,
}

impl devices::Bus for DeviceBus {
    fn read(&mut self, address: u32, bytes: u8) -> Option<u32> {
        assert_eq!((address, bytes), (0xcc000004, 2));
        Some(0x8002)
    }

    fn write(&mut self, address: u32, bytes: u8, value: u32) -> bool {
        self.writes.push((address, bytes, value));
        true
    }

    fn read_spr(&mut self, number: u16) -> Option<u32> {
        match number {
            268 | 269 => Some(self.time_base[usize::from(number - 268)]),
            920 => Some(self.hid2),
            _ => None,
        }
    }

    fn write_spr(&mut self, number: u16, value: u32) -> bool {
        match number {
            284 | 285 => self.time_base[usize::from(number - 284)] = value,
            920 => self.hid2 = value,
            _ => return false,
        }
        true
    }

    fn maintain_memory(&mut self, operation: devices::Maintenance) {
        self.maintenance.push(operation);
    }

    fn zero_cache_block(&mut self, address: u32, locked: bool) -> bool {
        self.zeroed.push((address, locked));
        true
    }

    fn machine_state_changed(&mut self, state: &mut devices::State) {
        assert_eq!(state.msr, 0x12348000);
        assert_eq!(state.pc, 0x80004008);
        self.interrupt_checks += 1;
        state.pc = 0x8000400c;
    }
}


struct FloatRam(Vec<u8>);

impl floats::Bus for FloatRam {
    fn read(&mut self, _: u32, _: u8) -> Option<u32> { None }
    fn write(&mut self, _: u32, _: u8, _: u32) -> bool { false }

    fn read_wide(&mut self, address: u32, bytes: u8) -> Option<u64> {
        let at = address.checked_sub(0x90001000)? as usize;
        let mut raw = [0; 8];
        raw[8 - bytes as usize..].copy_from_slice(self.0.get(at..at + bytes as usize)?);
        Some(u64::from_be_bytes(raw))
    }

    fn write_wide(&mut self, address: u32, bytes: u8, value: u64) -> bool {
        let at = (address - 0x90001000) as usize;
        let Some(buffer) = self.0.get_mut(at..at + bytes as usize) else { return false };
        buffer.copy_from_slice(&value.to_be_bytes()[8 - bytes as usize..]);
        true
    }

    fn read_spr(&mut self, number: u16) -> Option<u32> {
        match number {
            912 => Some(0),
            913 => Some(0x02060106), // load s8 at scale 2, store s8 at scale 1
            915 => Some(0x00030000),
            _ => None,
        }
    }
}

fn float_checks() {
    let mut state = floats::State { pc: 0x80004000, ..Default::default() };
    state.r[4] = 0x90001000;
    state.r[5] = 12;
    state.fpr[2][1] = 42.0_f64.to_bits();
    let mut ram = FloatRam(vec![0xa1; 12]);
    ram.0[..8].copy_from_slice(&0xbf800000_7fa00200_u64.to_be_bytes());
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 2),
        floats::Exit::Memory { pc: 0x80004004, address: 0x90001008, bytes: 8 });
    assert_eq!(state.r[4], 0x90001000);
    assert_eq!(&ram.0[8..], &[0xa1; 4]);
    assert_eq!(state.fpr[0], [(-1.0_f64).to_bits(), 0x7ff4_0040_0000_0000]);

    ram.0.resize(48, 0);
    ram.0[20] = 0x80;
    ram.0[24..32].copy_from_slice(&(-2.0_f64).to_be_bytes());
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 6),
        floats::Exit::InvalidQuantization { pc: 0x80004018, number: 915, kind: 3 });
    assert_eq!(&ram.0[8..16], &0xbf800000_7fa00200_u64.to_be_bytes());
    assert_eq!(&ram.0[17..19], &[0xc0, 2]);
    assert_eq!(state.fpr[1], [(-32.0_f64).to_bits(), 1.0_f64.to_bits()]);
    assert_eq!(state.fpr[2], [(-2.0_f64).to_bits(), 42.0_f64.to_bits()]);
    assert_eq!(&ram.0[32..40], &(-2.0_f64).to_be_bytes());
    assert_eq!(state.r[4], 0x90001020);
    state.pc += 4;
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 4), floats::Exit::Budget);
    assert_eq!(state.fpr[3], [0xfff4_0040_0000_0000, 32.0_f64.to_bits()]);
    assert_eq!(state.fpr[2], [0xfff4_0040_0000_0000, 42.0_f64.to_bits()]);

    state.cr = 0x1234_5678;
    state.fpscr = 0x0000_3001;
    state.fpr[4][0] = 0x0100_0880;
    state.fpr[5][1] = 123;
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 1), floats::Exit::Budget);
    assert_eq!(state.fpscr, 0x6100_3080);
    assert_eq!(state.cr, 0x1634_5678);
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 1), floats::Exit::Budget);
    assert_eq!(state.fpscr, 0xf100_3080);
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 3), floats::Exit::Budget);
    assert_eq!(state.fpscr, 0x7100_3080);
    assert_eq!(state.cr, 0x1734_5678);
    assert_eq!(state.fpr[5], [0xfff8_0000_7100_3080, 123]);
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 3), floats::Exit::Budget);
    assert_eq!(state.fpscr, 0x1000_3085);
    assert_eq!(state.cr, 0x1131_5678);
    assert_eq!(state.fpr[6][0], 0xfff8_0000_7100_3080);
    assert_eq!(floats::run_with_bus(&mut state, &mut ram, 4), floats::Exit::Budget);
    assert_eq!(state.cr, 0x8131_5670);

    let base = 0x90001000;
    let mut memory = [0; 32];
    memory[..6].copy_from_slice(&[0x12, 0x34, 0x56, 0x78, 0x80, 0x02]);
    memory[12..20].copy_from_slice(&0x3ff0_0000_3f80_0000_u64.to_be_bytes());
    state.r[0] = 1;
    state.r[9] = base;
    state.r[10] = base;
    state.r[12] = 4;
    state.r[13] = 2;
    state.r[17] = base + 8;
    state.r[18] = 8;
    state.r[19] = 12;
    state.r[20] = 8;
    state.fpr[9][1] = 321;
    assert_eq!(floats::run(&mut state, &mut memory, base, 11),
        floats::Exit::Memory { pc: 0x80004084, address: base + 32, bytes: 4 });
    assert_eq!(state.r[8], 0x1234_5678);
    assert_eq!(state.r[10], base + 6);
    assert_eq!(state.r[11], 0xffff_8002);
    assert_eq!(memory[6], 0x78);
    assert_eq!(state.r[14], 0x7856_3412);
    assert_eq!(&memory[8..10], &[0x78, 0x56]);
    assert_eq!(state.r[16], 0x5678);
    assert_eq!(state.r[17], base + 24);
    assert_eq!(state.fpr[9], [0x3ff0_0000_3f80_0000, 321]);
    assert_eq!(state.fpr[10], [1.0_f64.to_bits(); 2]);
    assert_eq!(&memory[20..24], &0x3f80_0000_u32.to_be_bytes());
    assert_eq!(&memory[24..32], &0x3ff0_0000_3f80_0000_u64.to_be_bytes());
    state.pc += 4;
    state.summary_overflow = true;
    assert_eq!(floats::run(&mut state, &mut memory, base, 3), floats::Exit::Budget);
    assert_eq!(state.r[7], 0x5678);
    assert_eq!(state.cr, 0x5195_5670);
    assert_eq!(floats::run(&mut state, &mut memory, base, 1), floats::Exit::Budget);
    assert_eq!(state.r[21], 0);
    assert!(state.carry);
    assert_eq!(state.cr, 0x3195_5670);
    assert_eq!(floats::run(&mut state, &mut memory, base, 1), floats::Exit::Budget);
    assert_eq!(state.r[22], 0xedcb_a988);
    assert!(!state.carry);
    assert_eq!(floats::run(&mut state, &mut memory, base, 2), floats::Exit::Budget);
    assert_eq!(state.r[23], 0xedcb_a987);
    assert_eq!(state.r[24], u32::MAX - 1);
    assert!(state.carry);

    state.r[20] = 0x2000_aaff;
    state.r[25] = u32::MAX;
    state.r[26] = 1;
    state.r[27] = i32::MAX as u32;
    assert_eq!(floats::run(&mut state, &mut memory, base, 9), floats::Exit::Budget);
    assert_eq!(&state.r[21..25], &[0, 2, 0x8000_0000, u32::MAX]);
    assert_eq!(state.r[28], 0xc000_aa7f);
    assert_eq!(state.r[29], 0x8000_aa7f);
    assert_eq!(state.r[30], 0x0000_aa7f);
    assert_eq!(state.cr, 0x9185_5670);
    assert!(!state.carry && !state.overflow && !state.summary_overflow);

    state.r[3] = 0x8000_0000;
    state.r[4] = 0x8000_0001;
    state.r[6] = 32;
    state.r[31] = 64;
    assert_eq!(floats::run(&mut state, &mut memory, base, 3), floats::Exit::Budget);
    assert_eq!(&state.r[7..10], &[0, 0x8000_0001, u32::MAX]);
    assert!(state.carry);
    assert_eq!(floats::run(&mut state, &mut memory, base, 1), floats::Exit::Budget);
    assert_eq!(state.r[10], 0xc000_0000);
    assert!(!state.carry);
    assert_eq!(floats::run(&mut state, &mut memory, base, 4), floats::Exit::Budget);
    assert_eq!(&state.r[11..15], &[0xc000_0000, 32, u32::MAX, u32::MAX]);
    assert!(state.carry);
    state.r[4] = base;
    state.r[30] = 0x1234abcd;
    state.r[31] = 0x2345bcde;
    assert_eq!(floats::run(&mut state, &mut memory, base, 1), floats::Exit::Budget);
    assert_eq!(&memory[4..12], &0x1234abcd2345bcde_u64.to_be_bytes());
    state.r[4] = base + 1;
    assert_eq!(floats::run(&mut state, &mut memory, base, 1),
        floats::Exit::Memory { pc: 0x800040ec, address: base + 13, bytes: 4 });
    state.r[4] = base;
    assert_eq!(floats::run(&mut state, &mut memory, base, 1), floats::Exit::Budget);
    assert_eq!(&state.r[30..], &[0x3ff0_0000, 0x3f80_0000]);
    state.r[20..24].copy_from_slice(&[0x8000_0000, u32::MAX, 2, 0]);
    assert_eq!(floats::run(&mut state, &mut memory, base, 5), floats::Exit::Budget);
    assert_eq!(&state.r[24..29], &[0x8000_0000, u32::MAX, 1, u32::MAX, 0]);
    assert!(state.summary_overflow && state.overflow);
    assert_eq!(state.cr >> 28, 9);
    assert_eq!(floats::run(&mut state, &mut memory, base, 1), floats::Exit::Budget);
    assert_eq!(state.r[29], 0x4000_0000);
    assert!(state.summary_overflow && !state.overflow);
    assert_eq!(state.cr >> 28, 5);

    let mut vector = [0u8; 12];
    state.msr = 0x0000_a032;
    state.r[4] = 1;
    assert_eq!(floats::run(&mut state, &mut vector, 0xc00, 1), floats::Exit::Budget);
    assert_eq!(state.pc, 0xc00);
    assert_eq!(state.srr0, 0x8000410c);
    assert_eq!(state.srr1, 0x0000_a032);
    assert_eq!(state.msr, 0);
    assert_eq!(floats::run(&mut state, &mut vector, 0xc00, 1),
        floats::Exit::Unsupported { pc: 0xc00, word: 0 });
    vector[..4].copy_from_slice(&0x60840008_u32.to_be_bytes());
    vector[4..8].copy_from_slice(&0x7c0004ac_u32.to_be_bytes());
    vector[8..].copy_from_slice(&0x4c000064_u32.to_be_bytes());
    assert_eq!(floats::run(&mut state, &mut vector, 0xc00, 4), floats::Exit::Outside(0x80004110));
    assert_eq!(state.r[4], 9);
    assert_eq!(state.r[3], 12);
    assert_eq!(state.msr, 0x0000_a032);
    assert_eq!(state.exception_vector, None);
}

fn main() {
    budget_checks();
    float_checks();
    float_compare_checks();
    float_conversion_checks();
    float_product_checks();
    float_division_checks();
    float_sum_checks();
    float_rounding_checks();
    fused_float_checks();
    reciprocal_sqrt_estimate_checks();
    reciprocal_estimate_checks();
    paired_sum_checks();
    let mut state = State { pc: 0x80004000, ctr: 2, summary_overflow: true, ..State::default() };
    state.r[0] = 1000;
    state.r[4] = 0x90001000;
    let mut ram = [0; 8];

    assert_eq!(run(&mut state, &mut ram, 0x90001000, 3), Exit::Budget);
    assert_eq!(state.pc, 0x80004010);
    assert_eq!(state.r[3], u32::MAX);
    assert_eq!((state.cr >> 20) & 15, 9);

    assert_eq!(
        run(&mut state, &mut ram[..4], 0x90001000, 10),
        Exit::Memory { pc: 0x80004014, address: 0x90001004, bytes: 4 },
    );
    assert_eq!(state.pc, 0x80004014);
    assert_eq!(state.r[3], 1);
    assert_eq!(ram, [0; 8]);

    assert_eq!(run(&mut state, &mut ram, 0x90001000, 40), Exit::Outside(0x800040a8));
    assert_eq!(&ram[4..], &[0, 0, 0, 3]);
    assert_eq!(state.r[5], 3);
    assert_eq!(state.r[6], 3);
    assert_eq!(state.ctr, 0);
    assert_eq!(state.lr, 0x80004024);
    assert_eq!(state.cr >> 28, 5);

    let mut state = State { pc: 0x80004038, ..State::default() };
    state.r[1] = 0x90001004;
    state.r[4] = 0x90001004;
    let mut ram = [0, 0, 0, 0, 0, 0, 0x80, 1, 0, 0];
    assert_eq!(
        run(&mut state, &mut ram[..2], 0x90001000, 1),
        Exit::Memory { pc: 0x80004038, address: 0x90001000, bytes: 4 },
    );
    assert_eq!(state.r[1], 0x90001004);
    assert_eq!(run(&mut state, &mut ram, 0x90001000, 3), Exit::Budget);
    assert_eq!(state.pc, 0x80004044);
    assert_eq!(&ram[..4], &0x90001004u32.to_be_bytes());
    assert_eq!(state.r[1], 0x90001000);
    assert_eq!(state.r[4], 0x90001008);
    assert_eq!(state.r[7], 0xffff8001);
    assert_eq!(&ram[8..], &[0x80, 1]);

    let mut state = State { pc: 0x80004048, cr: 0xa123456f, ..State::default() };
    state.r[7] = 0x1abcdef2;
    state.r[8] = 0x8000405c;
    assert_eq!(run(&mut state, &mut [], 0, 10), Exit::Outside(0x800040a8));
    assert_eq!(state.ctr, 0x8000405c);
    assert_eq!(state.lr, 0x80004050);
    assert_eq!(state.r[9], state.lr);
    assert_eq!(state.r[10], 0x11234562);

    state.pc = 0x80004064;
    state.r[11] = 0x12345678;
    state.r[12] = 0xfedcba98;
    state.r[14] = 40;
    assert_eq!(run(&mut state, &mut [], 0, 3), Exit::Outside(0x80004070));
    assert_eq!(state.r[12], 0x34dcba12);
    assert_eq!(state.r[13], 0x34567812);
    assert_eq!(state.cr >> 28, 4);
    assert_eq!(state.lr, 0x80004070);

    let mut state = linked::State { pc: 0x80004000, ..Default::default() };
    assert_eq!(linked::run(&mut state, &mut [], 0, 1), linked::Exit::Budget);
    assert_eq!(state.pc, 0x80005000);
    assert_eq!(linked::run(&mut state, &mut [], 0, 2), linked::Exit::Budget);
    assert_eq!(state.r[3], 7);
    assert_eq!(state.lr, 0x80004004);
    assert_eq!(linked::run(&mut state, &mut [], 0, 1),
        linked::Exit::Unsupported { pc: 0x80004004, word: 0x44000000 });
    assert_eq!(state.pc, 0x80004004);

    state.pc = 0x80004008;
    state.ctr = 0x80005008;
    assert_eq!(linked::run(&mut state, &mut [], 0, 2), linked::Exit::Outside(0x8000500c));
    assert_eq!(state.r[3], 11);

    let mut state = linked::State {
        pc: 0x80006000,
        msr: 0x20,
        srr0: 0x4000,
        ..Default::default()
    };
    let mut map = WiiCodeMap::default();
    assert_eq!(
        linked::run_with_bus(&mut state, &mut map, 10),
        linked::Exit::Unsupported { pc: 0x4004, word: 0x44000000 },
    );
    assert_eq!(state.lr, 0x4004);
    assert_eq!(state.r[3], 7);

    state.pc = 0x6000;
    state.srr0 = 0x80006004;
    state.srr1 = 0x20;
    state.r[5] = 0x20;
    assert_eq!(
        linked::run_with_bus(&mut state, &mut map, 3),
        linked::Exit::Outside(0x8000600c),
    );
    assert_eq!(state.r[4], 5);
    assert!(state.instruction_relocation_enabled());

    let mut interrupt_bus = WiiCodeMap { interrupt: true, ..Default::default() };
    let mut state = linked::State {
        pc: 0x80005008,
        msr: 0x30,
        ..Default::default()
    };
    assert_eq!(linked::run_with_bus(&mut state, &mut interrupt_bus, 1), linked::Exit::Outside(0x8000500c));
    assert!(interrupt_bus.interrupt);
    for (vector, prefix_bit) in [(0x500, 0), (0xfff00500, 0x40)] {
        state.pc = 0x80005008;
        state.msr = 0x8030 | prefix_bit;
        interrupt_bus.interrupt = true;
        assert_eq!(linked::run_with_bus(&mut state, &mut interrupt_bus, 0), linked::Exit::Budget);
        assert_eq!(state.pc, 0x80005008);
        assert_eq!(linked::run_with_bus(&mut state, &mut interrupt_bus, 1), linked::Exit::Budget);
        assert_eq!(state.pc, vector + 4);
        assert_eq!(state.srr0, 0x80005008);
        assert_eq!(state.srr1, 0x8030 | prefix_bit);
        assert_eq!(state.msr, prefix_bit);
        assert_eq!(state.r[7], state.srr0);
        assert_eq!(linked::run_with_bus(&mut state, &mut interrupt_bus, 5), linked::Exit::Outside(0x8000500c));
        assert_eq!(interrupt_bus.saved_pc, Some(0x80005008));
        assert_eq!(state.r[8], 8);
        assert_eq!(state.msr, 0x8030 | prefix_bit);
        assert!(!interrupt_bus.interrupt);
    }

    state.pc = 0x80005008;
    state.msr = 0x8030;
    interrupt_bus.decrementer = true;
    assert_eq!(linked::run_with_bus(&mut state, &mut interrupt_bus, 1), linked::Exit::Budget);
    assert_eq!(state.pc, 0x904);
    assert_eq!(state.r[7], 0x80005008);
    assert_eq!(state.srr1, 0x8030);
    assert!(!interrupt_bus.decrementer);
    assert_eq!(linked::run_with_bus(&mut state, &mut interrupt_bus, 1), linked::Exit::Budget);
    assert_eq!(state.pc, 0x80005008);
    assert_eq!(state.msr, 0x8030);

    let mut state = devices::State { pc: 0x80004000, msr: 0x20, ..Default::default() };
    state.r[5] = 0x12348000;
    state.r[6] = 0xcc000000;
    let mut bus = DeviceBus::default();
    assert_eq!(devices::run_with_bus(&mut state, &mut bus, 7), devices::Exit::SpecialRegister {
        pc: 0x8000401c, number: 921, write: false
    });
    assert_eq!(state.r[3], 0x20);
    assert_eq!(state.r[7], 0xffff8002);
    assert_eq!(state.r[8], 0x12348000);
    assert_eq!(state.r[9], 0);
    assert_eq!(bus.interrupt_checks, 1);
    assert_eq!(bus.writes, [(0xcc000002, 2, 0x8000)]);

    state.pc = 0x80004020;
    state.r[6] = 0xe0000000;
    state.r[5] = 35;
    state.r[1] = 47;
    assert_eq!(devices::run_with_bus(&mut state, &mut bus, 6), devices::Exit::Budget);
    assert_eq!(bus.maintenance, [
        devices::Maintenance::Prefetch(0xe0000023),
        devices::Maintenance::StoreDataBlock(0xe0000000),
        devices::Maintenance::Synchronize,
        devices::Maintenance::SynchronizeInstructions,
        devices::Maintenance::OrderDeviceAccess,
    ]);
    assert_eq!(bus.zeroed, [(0xe0000020, true)]);
    state.r[10] = 0x1234_5678;
    state.r[11] = 0x89ab_cdef;
    assert_eq!(devices::run_with_bus(&mut state, &mut bus, 5), devices::Exit::Budget);
    assert_eq!(&state.r[12..15], &[0x1234_5678, 0x89ab_cdef, 0x89ab_cdef]);
    assert_eq!(devices::run_with_bus(&mut state, &mut bus, 5), devices::Exit::Outside(0x80004060));
    assert_eq!(bus.maintenance[5..], [
        devices::Maintenance::FlushDataBlock(0xe000002f),
        devices::Maintenance::PrefetchForStore(0xe000002f),
        devices::Maintenance::InvalidateDataBlock(0xe000002f),
        devices::Maintenance::AllocateDataBlock(0xe000002f),
        devices::Maintenance::InvalidateInstructionBlock(0xe000002f),
    ]);



}

fn float_compare_checks() {
    const START: u32 = 0x80004000;
    const QUIET_NAN: u64 = 0x7ff8000000000011;
    const SIGNALING_NAN: u64 = 0xfff0000000000011;
    let mut state = comparisons::State {
        pc: START,
        cr: 0xdeadbeef,
        fpscr: 0x10000,
        ..Default::default()
    };
    state.fpr[0] = [0, 1.0f64.to_bits()];
    state.fpr[1] = [(-0.0f64).to_bits(), 2.0f64.to_bits()];
    assert_eq!(comparisons::run(&mut state, &mut [], 0, 1), comparisons::Exit::Budget);
    assert_eq!(state.cr, 0xde2dbeef); // signed zero compares equal
    assert_eq!(state.fpscr, 0x12000); // retain the FPRF class bit
    state.fpr[1][0] = QUIET_NAN;
    assert_eq!(comparisons::run(&mut state, &mut [], 0, 2), comparisons::Exit::Budget);
    assert_eq!(state.cr, 0xde2d4e1f); // unordered in CR6, lane 1 greater in CR4
    assert_eq!(state.fpscr, 0x14000);

    for (left, enable_invalid, flags) in [
        (QUIET_NAN, 0, 0xa0080000),
        (SIGNALING_NAN, 0, 0xa1080000),
        (SIGNALING_NAN, 0x80, 0xe1000000),
    ] {
        state.pc = START + 12;
        state.fpscr = enable_invalid;
        state.fpr[1][1] = left;
        assert_eq!(comparisons::run(&mut state, &mut [], 0, 1), comparisons::Exit::Budget);
        assert_eq!(state.cr >> 28, 1);
        assert_eq!(state.fpscr, flags | enable_invalid | 0x1000);
    }
}

fn float_conversion_checks() {
    const START: u32 = 0x80004010;
    const PACKED: u64 = 0xfff8_0000_0000_0000;
    const FPRF: u32 = 0x0001_2000;
    const INEXACT: u32 = 0x8202_0000;
    const ROUND_AWAY: u32 = 0x0004_0000;
    for (value, mode, expected, flags) in [
        (2.5f64, 0, 2i32, INEXACT),
        (3.5, 0, 4, INEXACT | ROUND_AWAY),
        (2.75, 1, 2, INEXACT),
        (-2.25, 2, -2, INEXACT),
        (-2.25, 3, -3, INEXACT | ROUND_AWAY),
        (f64::from(i32::MIN), 0, i32::MIN, 0),
        (f64::from(i32::MAX), 0, i32::MAX, 0),
        (f64::INFINITY, 0, i32::MAX, 0xa000_0100),
        (-f64::INFINITY, 0, i32::MIN, 0xa000_0100),
        (f64::NAN, 0, i32::MIN, 0xa000_0100),
    ] {
        let mut state = comparisons::State { pc: START, fpscr: FPRF | mode, ..Default::default() };
        state.fpr[1][0] = value.to_bits();
        state.fpr[2][1] = 17;
        assert_eq!(comparisons::run(&mut state, &mut [], 0, 1), comparisons::Exit::Budget);
        assert_eq!(state.fpr[2], [PACKED | u64::from(expected as u32), 17]);
        assert_eq!(state.fpscr, FPRF | mode | flags);
    }

    let mut state = comparisons::State {
        pc: START + 4, fpscr: 2, cr: 0x2345_6789, ..Default::default()
    };
    state.fpr[1][0] = (-0.25f64).to_bits();
    assert_eq!(comparisons::run(&mut state, &mut [], 0, 1), comparisons::Exit::Outside(START + 8));
    assert_eq!(state.fpr[2][0], PACKED | 1 << 32);
    assert_eq!(state.cr, 0x2845_6789);
    assert_eq!(state.fpscr, INEXACT | 2);

    state.pc = START + 4;
    state.fpr[1][0] = 0x7ff0_0000_0000_0001; // signaling NaN
    state.fpscr = 0x80 | 0x0006_0000; // enable invalid, with old FI and FR
    assert_eq!(comparisons::run(&mut state, &mut [], 0, 1), comparisons::Exit::Outside(START + 8));
    assert_eq!(state.fpr[2][0], PACKED | 1 << 32);
    assert_eq!(state.fpscr, 0xe100_0180);
    assert_eq!(state.cr, 0x2e45_6789);
}

fn float_rounding_checks() {
    const START: u32 = 0x80004000;
    const FX_XX: u32 = 0x8200_0000;
    const FI: u32 = 1 << 17;
    const FR: u32 = 1 << 18;
    let mut state = rounding::State::default();
    let bits = f64::to_bits;

    let halfway = 1.0 + 2.0f64.powi(-24);
    let next = f64::from(f32::from_bits(0x3f80_0001));
    for (input, directions) in [(halfway, [1.0, 1.0, next, 1.0]), (-halfway, [-1.0, -1.0, -1.0, -next])] {
        for (mode, expected) in directions.into_iter().enumerate() {
            state.pc = START;
            state.fpscr = mode as u32 | FI | FR;
            state.cr = 0xabcd_1234;
            state.fpr[1] = [bits(input), bits(19.0)];
            assert_eq!(rounding::run(&mut state, &mut [], 0, 1), rounding::Exit::Budget);
            assert_eq!(state.fpr[2], [bits(expected); 2]);
            let class = if input.is_sign_negative() { 0x8000 } else { 0x4000 };
            let rounded = if expected.abs() > input.abs() { FR } else { 0 };
            assert_eq!(state.fpscr, FX_XX | FI | rounded | class | mode as u32);
            assert_eq!(state.cr, 0xa8cd_1234);
        }
    }

    let just_below_normal = f64::from_bits(bits(f64::from(f32::MIN_POSITIVE)) - 1);
    for (input, mode, expected, flags) in [
        (-0.0, 0, -0.0, 0x12000),
        (f64::NEG_INFINITY, 0, f64::NEG_INFINITY, 0x9000),
        (f64::from(f32::from_bits(1)), 0, f64::from(f32::from_bits(1)), 0x14000),
        (just_below_normal, 0, f64::from(f32::MIN_POSITIVE), FX_XX | FI | FR | 0x4000),
        (-just_below_normal, 4, -0.0, FX_XX | FI | 0x12000),
    ] {
        state.pc = START + 4;
        state.fpscr = mode | FI | FR;
        state.cr = 0x7654_3210;
        state.fpr[1][0] = bits(input);
        assert_eq!(rounding::run(&mut state, &mut [], 0, 1), rounding::Exit::Outside(START + 8));
        assert_eq!(state.fpr[0], [bits(expected); 2]);
        assert_eq!(state.fpscr, mode | flags);
        assert_eq!(state.cr, 0x7654_3210);
    }

    state.pc = START;
    state.fpscr = FI | FR;
    state.fpr[1][0] = 0xfff8_1234_6000_0001;
    assert_eq!(rounding::run(&mut state, &mut [], 0, 1), rounding::Exit::Budget);
    assert_eq!(state.fpr[2], [0xfff8_1234_6000_0000; 2]);
    assert_eq!(state.fpscr, 0x11000);

    state.pc = START;
    state.fpscr = 0;
    state.fpr[1][0] = 0x7ff0_0000_0000_0001;
    assert_eq!(rounding::run(&mut state, &mut [], 0, 1), rounding::Exit::Budget);
    assert_eq!(state.fpr[2], [0x7ff8_0000_0000_0000; 2]);
    assert_eq!(state.fpscr, 0xa101_1000);

    state.pc = START;
    state.fpscr = 0x4000 | 0x80 | FI | FR;
    state.fpr[2] = [3, 5];
    assert_eq!(rounding::run(&mut state, &mut [], 0, 1), rounding::Exit::Budget);
    assert_eq!(state.fpr[2], [3, 5]);
    assert_eq!(state.fpscr, 0xe100_4080);
    assert_eq!(state.cr >> 24 & 15, 14);
}

fn float_product_checks() {
    const START: u32 = 0x80004000;
    let bits = f64::to_bits;
    let mut state = products::State::default();
    for (offset, expected) in [(0, [6.0, 9.0]), (4, [6.0, 6.0]), (8, [6.0, -20.0]), (12, [6.0, -12.0]), (16, [10.0, -20.0])] {
        state.pc = START + offset;
        state.fpr[1] = [bits(2.0), bits(-4.0)];
        state.fpr[2] = [bits(3.0), bits(5.0)];
        state.fpr[3][1] = bits(9.0);
        assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
        assert_eq!(state.fpr[3], expected.map(bits));
        assert_eq!(state.fpscr & 0x1f000, 0x4000);
    }

    // The 25-bit multiplier can create a tie at the binary32 rounding boundary.
    for (mode, expected) in [(0, 1.0), (2, f64::from(f32::from_bits(0x3f800001)))] {
        state.pc = START + 4;
        state.fpscr = mode;
        state.fpr[1][0] = bits(1.0);
        state.fpr[2][0] = bits(1.0 + 5.0 / 67108864.0);
        assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected); 2]);
    }

    state.pc = START;
    state.fpscr = 2;
    state.fpr[1][0] = bits(1.0) + 1;
    state.fpr[2][0] = bits(1.0) + 1;
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert_eq!(state.fpr[3][0], bits(1.0) + 3);

    for (mode, expected, class) in [(0, -0.0, 0x12), (3, -f64::from(f32::from_bits(1)), 0x18), (7, -0.0, 0x12)] {
        state.pc = START + 4;
        state.fpscr = mode;
        state.fpr[1][0] = bits(-2.0f64.powi(-149));
        state.fpr[2][0] = bits(0.5);
        assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected); 2]);
        assert_eq!(state.fpscr >> 12 & 31, class);
    }

    state.pc = START;
    state.fpscr = 0x80;
    state.fpr[1][0] = bits(f64::INFINITY);
    state.fpr[2][0] = bits(0.0);
    state.fpr[3][0] = bits(99.0);
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert_eq!(state.fpr[3][0], bits(99.0));
    assert_eq!(state.fpscr, 0xe0100080);
    assert_eq!(state.cr >> 24 & 15, 14);
}

fn float_division_checks() {
    const START: u32 = 0x80004014;
    let bits = f64::to_bits;
    let mut state = products::State::default();
    for (mode, expected) in [(0, bits(0.1)), (1, bits(0.1) - 1), (2, bits(0.1)), (3, bits(0.1) - 1)] {
        state.pc = START;
        state.fpscr = mode;
        state.fpr[1][0] = bits(1.0);
        state.fpr[2][0] = bits(10.0);
        state.fpr[3][1] = 9;
        assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
        assert_eq!(state.fpr[3], [expected, 9]);
        assert_eq!(state.fpscr, 0x4000 | mode);
    }

    for (mode, expected) in [(0, 0x3eaa_aaab), (1, 0x3eaa_aaaa), (2, 0x3eaa_aaab)] {
        state.pc = START + 4;
        state.fpscr = mode;
        state.fpr[2][0] = bits(3.0);
        assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(f64::from(f32::from_bits(expected))); 2]);
    }

    state.pc = START + 4;
    state.fpscr = 0x4010; // enable divide-by-zero and keep old FPRF
    state.fpr[3] = [19, 20];
    state.fpr[2][0] = bits(-0.0);
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert_eq!(state.fpr[3], [19, 20]);
    assert_eq!(state.fpscr, 0xc400_4010);
    assert_eq!(state.cr >> 24 & 15, 12);

    state.pc = START + 8;
    state.fpscr = 0x10;
    state.fpr[1] = [bits(1.0), bits(6.0)];
    state.fpr[2] = [bits(-0.0), bits(2.0)];
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert_eq!(state.fpr[3], [bits(f64::NEG_INFINITY), bits(3.0)]);
    assert_eq!(state.fpscr, 0xc400_9010);

    state.pc = START;
    state.fpscr = 0x60000;
    state.fpr[1][0] = bits(0.0);
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert!(f64::from_bits(state.fpr[3][0]).is_nan());
    assert_eq!(state.fpscr, 0xa021_1000);
}

fn float_sum_checks() {
    const START: u32 = 0x80004020;
    let bits = f64::to_bits;
    let mut state = products::State::default();
    for (mode, expected) in [(0, 1.0), (1, f64::from(f32::from_bits(0x3f7fffff))), (2, 1.0)] {
        state.pc = START;
        state.fpscr = mode;
        state.fpr[1][0] = bits(1.0);
        state.fpr[2][0] = bits(2.0f64.powi(-200));
        assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected); 2]);
    }

    state.pc = START + 4;
    state.fpscr = 3;
    state.fpr[1][0] = bits(12.0);
    state.fpr[2][0] = bits(-12.0);
    state.fpr[3][1] = 9;
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert_eq!(state.fpr[3], [bits(-0.0), 9]);
    assert_eq!(state.fpscr, 0x12003);

    state.pc = START + 8;
    state.fpscr = 0;
    state.fpr[1] = [bits(5.5), bits(-6.0)];
    state.fpr[2] = [bits(2.0), bits(4.0)];
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Outside(START + 12));
    assert_eq!(state.fpr[3], [bits(3.5), bits(-10.0)]);

    state.pc = START;
    state.fpscr = 0x60080;
    state.fpr[1][0] = bits(f64::INFINITY);
    state.fpr[2][0] = bits(f64::INFINITY);
    assert_eq!(products::run(&mut state, &mut [], 0, 1), products::Exit::Budget);
    assert_eq!(state.fpr[3], [bits(3.5), bits(-10.0)]);
    assert_eq!(state.fpscr, 0xe0800080);
}

fn fused_float_checks() {
    const START: u32 = 0x80004000;
    let bits = f64::to_bits;
    let mut state = fused::State { pc: START, ..fused::State::default() };
    state.fpr[0][0] = bits(1.0 + 2.0_f64.powi(-24));
    state.fpr[1][0] = bits(-(1.0 + 2.0_f64.powi(-23)));
    assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
    assert_eq!(state.fpr[1], [bits(2.0_f64.powi(-48)); 2]);
    assert_eq!(state.fpscr, 0x4000);

    for (index, expected) in [[2.0, -23.0], [10.0, -7.0], [-2.0, 23.0], [-10.0, 7.0], [10.0, -1.0], [14.0, -7.0], [10.0, -7.0]].into_iter().enumerate() {
        state.pc = START + 36 + index as u32 * 4;
        state.fpscr = 0;
        state.fpr[1] = [2.0, -3.0].map(bits);
        state.fpr[2] = [3.0, 5.0].map(bits);
        state.fpr[4] = [4.0, 8.0].map(bits);
        let destination = if index == 6 { 2 } else { 3 };
        assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
        assert_eq!(state.fpr[destination], expected.map(bits));
        assert_eq!(state.fpscr & 0x0001_f000, if expected[0] < 0.0 { 0x8000 } else { 0x4000 });
    }

    // Both lanes write their result, while lane 0 classifies the pair and an
    // invalid operation in lane 1 is reported in FPSCR and the record field.
    state.pc = START + 40;
    state.fpscr = 0x80;
    state.fpr[1] = [2.0, f64::INFINITY].map(bits);
    state.fpr[2] = [3.0, 0.0].map(bits);
    state.fpr[4] = [4.0, 8.0].map(bits);
    assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
    assert_eq!(state.fpr[3][0], bits(10.0));
    assert!(f64::from_bits(state.fpr[3][1]).is_nan());
    assert_eq!(state.fpscr, 0xe010_4080);
    assert_eq!(state.cr >> 24 & 15, 14);

    for (index, expected) in [10.0, 10.0, 2.0, 2.0, -2.0, -2.0, -10.0, -10.0].into_iter().enumerate() {
        state.pc = START + (index as u32 + 1) * 4;
        state.fpscr = 0;
        state.fpr[1][0] = bits(2.0);
        state.fpr[2][0] = bits(3.0);
        state.fpr[4][0] = bits(4.0);
        state.fpr[3] = [0, bits(99.0)];
        assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected), bits(if index % 2 == 0 { expected } else { 99.0 })]);
        assert_eq!(state.fpscr, if expected < 0.0 { 0x8000 } else { 0x4000 });
    }

    // The exact result lies just above a binary32 midpoint, while a binary64
    // temporary would discard the tiny addend and round to the wrong single.
    let next_single = f64::from(f32::from_bits(0x3f80_0001));
    for (mode, expected) in [(0, next_single), (1, 1.0), (2, next_single), (3, 1.0)] {
        state.pc = START + 4;
        state.fpscr = mode;
        state.fpr[1][0] = bits(1.0 + 2.0_f64.powi(-24));
        state.fpr[2][0] = bits(1.0);
        state.fpr[4][0] = bits(2.0_f64.powi(-100));
        assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected); 2]);
        let fr = if expected == next_single { 0x4_0000 } else { 0 };
        assert_eq!(state.fpscr, 0x8202_4000 | fr | mode);
        assert_eq!(state.cr >> 24 & 15, 8);
    }

    // FRC alone has its significand reduced, keeping its binary64 exponent.
    for (a, c, b, expected) in [
        (1.0, 1.0 + 5.0 / 67_108_864.0, -1.0, 2.0_f64.powi(-24)),
        (f64::MIN_POSITIVE, f64::MAX, 0.0, 4.0),
    ] {
        state.pc = START + 4;
        state.fpscr = 0;
        state.fpr[1][0] = bits(a);
        state.fpr[2][0] = bits(c);
        state.fpr[4][0] = bits(b);
        assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected); 2]);
        assert_eq!(state.fpscr, 0x4000);
    }

    // Exception flags describe the rounded sum, never the intermediate product.
    for (a, c, mode, expected, fpscr) in [
        (2.0_f64.powi(-149), 0.5, 0, 0.0, 0x8a02_2000),
        (f64::from(f32::MAX), 4.0, 0, f64::INFINITY, 0x9206_5000),
        (f64::from(f32::MAX), 4.0, 1, f64::from(f32::MAX), 0x9202_4001),
    ] {
        state.pc = START + 4;
        state.fpscr = mode;
        state.fpr[1][0] = bits(a);
        state.fpr[2][0] = bits(c);
        state.fpr[4][0] = 0;
        assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
        assert_eq!(state.fpr[3], [bits(expected); 2]);
        assert_eq!(state.fpscr, fpscr);
    }

    // Double also has only one rounding, and signed cancellation follows RN.
    state.pc = START + 8;
    state.fpscr = 0;
    state.fpr[1][0] = bits(1.0) + 1;
    state.fpr[2][0] = bits(1.0) - 2;
    state.fpr[4][0] = bits(-1.0);
    assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
    assert_eq!(state.fpr[3][0], bits(-2.0_f64.powi(-104)));
    state.pc = START + 8;
    state.fpscr = 3;
    state.fpr[1][0] = bits(1.0);
    state.fpr[2][0] = bits(1.0);
    assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
    assert_eq!(state.fpr[3][0], bits(-0.0));

    // B wins over C when A is finite, while C's signaling NaN still raises VXSNAN.
    state.pc = START + 32;
    state.fpscr = 0;
    state.fpr[2][0] = 0x7ff0_0000_0000_0001;
    state.fpr[4][0] = 0xfff8_0040_0000_0000;
    assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
    assert_eq!(state.fpr[3][0], state.fpr[4][0]);
    assert_eq!(state.fpscr, 0xa101_1000);

    for (multiplier, addend, cause) in [(0.0, 1.0, 0x0010_0000), (1.0, f64::NEG_INFINITY, 0x0080_0000)] {
        state.pc = START + 4;
        state.fpscr = 0x80;
        state.fpr[1][0] = bits(f64::INFINITY);
        state.fpr[2][0] = bits(multiplier);
        state.fpr[4][0] = bits(addend);
        state.fpr[3] = [123, 456];
        assert_eq!(fused::run(&mut state, &mut [], 0, 1), fused::Exit::Budget);
        assert_eq!(state.fpr[3], [123, 456]);
        assert_eq!(state.fpscr, 0xe000_0080 | cause);
        assert_eq!(state.cr >> 24 & 15, 14);
    }
}

fn reciprocal_sqrt_estimate_checks() {
    const START: u32 = 0x80004000;
    const FI_FR: u32 = 0x0006_0000;
    let mut state = estimates::State { pc: START, ..estimates::State::default() };
    // Exact measured estimate values include both exponent parities, a table
    // interpolation, and normalization of the smallest subnormal input.
    for (input, expected) in [
        (1.0_f64.to_bits(), 0x3fef_fe80_0000_0000),
        (2.0_f64.to_bits(), 0x3fe6_9fa0_0000_0000),
        (3.9_f64.to_bits(), 0x3fe0_3451_b400_0000),
        (1, 0x617f_fe80_0000_0000),
        (0x000f_ffff_ffff_ffff, 0x5fe0_0008_2c00_0000),
        (f64::MAX.to_bits(), 0x1ff0_0008_2c00_0000),
    ] {
        state.pc = START;
        state.fpr[0] = [0, 0xcafe];
        state.fpr[1][0] = input;
        state.fpscr = FI_FR;
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[0], [expected, 0xcafe]);
        assert_eq!(state.fpscr, FI_FR | 0x4000);
    }

    for (input, expected, fpscr) in [
        (0_u64, f64::INFINITY.to_bits(), 0x8400_5000),
        ((-0.0_f64).to_bits(), f64::NEG_INFINITY.to_bits(), 0x8400_9000),
        (f64::INFINITY.to_bits(), 0, 0x0000_2000),
        (f64::NEG_INFINITY.to_bits(), 0x7ff8_0000_0000_0000, 0xa001_1200),
        ((-4.0_f64).to_bits(), 0x7ff8_0000_0000_0000, 0xa001_1200),
        (0xfff0_1234_5678_9abc, 0xfff8_1234_5678_9abc, 0xa101_1000),
        (0xfff8_1234_5678_9abc, 0xfff8_1234_5678_9abc, 0x0001_1000),
    ] {
        state.pc = START + 4;
        state.fpr[1][0] = input;
        state.fpscr = FI_FR;
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[2][0], expected);
        assert_eq!(state.fpscr, fpscr);
        assert_eq!(state.cr >> 24 & 15, fpscr >> 28);
    }

    for (input, enable, cause) in [((-4.0_f64).to_bits(), 0x80, 0xe000_0200), (0, 0x10, 0xc400_0000)] {
        state.pc = START + 4;
        state.fpr[1][0] = input;
        state.fpr[2] = [123, 456];
        state.fpscr = FI_FR | enable | 0x4000;
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[2], [123, 456]);
        assert_eq!(state.fpscr, cause | enable | 0x4000);
    }

    let widened = |value| f64::from(f32::from_bits(value)).to_bits();
    for (mode, lane1) in [(0, 0x3f01_a28e), (1, 0x3f01_a28d)] {
        state.pc = START + 8;
        state.fpr[1] = [1.3_f64.to_bits(), 3.9_f64.to_bits()];
        state.fpscr = FI_FR | mode;
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[2], [widened(0x3f60_88ad), widened(lane1)]);
        assert_eq!(state.fpscr, FI_FR | 0x4000 | mode);
    }

    state.pc = START + 8;
    state.fpr[1] = [(-0.0_f64).to_bits(), (-4.0_f64).to_bits()];
    state.fpscr = FI_FR | 0x90; // Paired form records both causes and writes both lanes.
    assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
    assert_eq!(state.fpr[2], [f64::NEG_INFINITY.to_bits(), 0x7ff8_0000_0000_0000]);
    assert_eq!(state.fpscr, 0xe400_9290);
}

fn reciprocal_estimate_checks() {
    const START: u32 = 0x8000400c;
    const FI_FR: u32 = 0x0006_0000;
    let mut state = estimates::State::default();
    for (input, expected, class) in [
        (1.0_f64.to_bits(), 0x3fef_ff00_0000_0000, 0x4000),
        (1.3_f64.to_bits(), 0x3fe8_9df5_a000_0000, 0x4000),
        ((-3.9_f64).to_bits(), 0xbfd0_6923_8000_0000, 0x8000),
        (1, 0x47ef_ffff_e000_0000, 0x4000),
        (0x37e0_0000_0000_0000, 0x47ef_ffff_e000_0000, 0x4000),
        (0x37f0_0000_0000_0000, 0x47ef_ff00_0000_0000, 0x4000),
        (0x47c0_0000_0000_0000, 0x381f_ff00_0000_0000, 0x4000),
        (0xc7d0_0000_0000_0000, (-0.0_f64).to_bits(), 0x12000),
    ] {
        state.pc = START;
        state.fpscr = FI_FR | 3;
        state.cr = 0x0123_4567;
        state.fpr[7][0] = input;
        state.fpr[0] = [0, 0xcafe];
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[0], [expected; 2]);
        assert_eq!(state.fpscr, FI_FR | class | 3);
        assert_eq!(state.cr, 0x0123_4567);
    }

    for (input, expected, fpscr) in [
        (0_u64, f64::INFINITY.to_bits(), 0x8400_5000),
        ((-0.0_f64).to_bits(), f64::NEG_INFINITY.to_bits(), 0x8400_9000),
        (f64::INFINITY.to_bits(), 0, 0x2000),
        (f64::NEG_INFINITY.to_bits(), (-0.0_f64).to_bits(), 0x12000),
        (0xfff0_0000_0000_0001, 0xfff8_0000_0000_0001, 0xa101_1000),
        (0xfff8_1234_5678_9abc, 0xfff8_1234_5678_9abc, 0x11000),
    ] {
        state.pc = START + 4;
        state.fpr[7][0] = input;
        state.fpscr = FI_FR;
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[2], [expected; 2]);
        assert_eq!(state.fpscr, fpscr);
        assert_eq!(state.cr >> 24 & 15, fpscr >> 28);
    }

    for (input, enable, flags) in [(0, 0x10, 0xc400_0000), (0x7ff0_0000_0000_0001, 0x80, 0xe100_0000)] {
        state.pc = START + 4;
        state.fpr[7][0] = input;
        state.fpr[2] = [123, 456];
        state.fpscr = FI_FR | enable | 0x4000;
        assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
        assert_eq!(state.fpr[2], [123, 456]);
        assert_eq!(state.fpscr, flags | enable | 0x4000);
    }

    state.pc = START + 8;
    state.fpr[7] = [0x7ff0_0000_0000_0001, (-0.0_f64).to_bits()];
    state.fpscr = FI_FR | 0x90;
    assert_eq!(estimates::run(&mut state, &mut [], 0, 1), estimates::Exit::Budget);
    assert_eq!(state.fpr[2], [0x7ff8_0000_0000_0001, f64::NEG_INFINITY.to_bits()]);
    assert_eq!(state.fpscr, 0xe501_1090);
    assert_eq!(state.cr >> 24 & 15, 14);
}

fn paired_sum_checks() {
    const START: u32 = 0x80004000;
    const FI_FR: u32 = 0x0006_0000;
    let bits = f64::to_bits;
    let mut state = paired_sums::State { pc: START, ..paired_sums::State::default() };
    state.fpscr = FI_FR;
    state.cr = 0x0123_4567;
    state.fpr[4] = [2.0, 30.0].map(bits);
    state.fpr[5] = [40.0, 3.0].map(bits);
    state.fpr[3] = [50.0, -7.0].map(bits);
    assert_eq!(paired_sums::run(&mut state, &mut [], 0, 1), paired_sums::Exit::Budget);
    assert_eq!(state.fpr[4], [5.0, -7.0].map(bits));
    assert_eq!(state.fpscr, FI_FR | 0x4000);
    assert_eq!(state.cr, 0x0123_4567);

    // Both lanes obey RN, while the FPSCR class comes from the positive sum.
    let next = f64::from(f32::from_bits(0x3f80_0001));
    for (mode, output) in [(2, [-1.0, next]), (3, [-next, 1.0])] {
        state.pc = START + 4;
        state.fpscr = FI_FR | mode;
        state.fpr[1] = [1.0, -10.0].map(bits);
        state.fpr[2] = [-20.0, 2.0_f64.powi(-150)].map(bits);
        state.fpr[3] = [-1.0 - 2.0_f64.powi(-24), -30.0].map(bits);
        assert_eq!(paired_sums::run(&mut state, &mut [], 0, 1), paired_sums::Exit::Budget);
        assert_eq!(state.fpr[2], output.map(bits));
        assert_eq!(state.fpscr, FI_FR | 0x4000 | mode);
        assert_eq!(state.cr, 0x0023_4567);
    }

    state.pc = START + 4;
    state.fpscr = FI_FR | 4;
    state.fpr[1][0] = bits(3.0);
    state.fpr[2][1] = bits(4.0);
    state.fpr[3][0] = bits(-f64::from(f32::from_bits(1)));
    assert_eq!(paired_sums::run(&mut state, &mut [], 0, 1), paired_sums::Exit::Budget);
    assert_eq!(state.fpr[2], [-0.0, 7.0].map(bits));

    // Converting C can quiet a signaling NaN without raising guest VXSNAN.
    state.pc = START + 4;
    state.fpscr = FI_FR;
    state.fpr[1][0] = bits(-0.0);
    state.fpr[2][1] = bits(-0.0);
    state.fpr[3][0] = 0x7ff0_1234_0000_0000;
    assert_eq!(paired_sums::run(&mut state, &mut [], 0, 1), paired_sums::Exit::Budget);
    assert_eq!(state.fpr[2], [0x7ff8_1234_0000_0000, bits(-0.0)]);
    assert_eq!(state.fpscr, FI_FR | 0x12000);

    // An invalid sum still writes both paired lanes with VE enabled.
    state.pc = START + 4;
    state.fpscr = FI_FR | 0x80;
    state.fpr[1][0] = bits(f64::INFINITY);
    state.fpr[2][1] = bits(f64::NEG_INFINITY);
    state.fpr[3][0] = bits(9.0);
    assert_eq!(paired_sums::run(&mut state, &mut [], 0, 1), paired_sums::Exit::Budget);
    assert_eq!(state.fpr[2], [bits(9.0), 0x7ff8_0000_0000_0000]);
    assert_eq!(state.fpscr, 0xe081_1080);
    assert_eq!(state.cr >> 24 & 15, 14);
}
"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let build = Command::new(rustc)
        .args(["--edition", "2024", "-D", "warnings"])
        .arg(harness)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let execution = Command::new(executable).output().unwrap();
    assert!(
        execution.status.success(),
        "{}",
        String::from_utf8_lossy(&execution.stderr)
    );
}

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        for file in [
            "generated.rs",
            "harness.rs",
            "fixture.dol",
            "linked.rs",
            "linked.dol",
            "budget.rs",
            "devices.rs",
            "floats.rs",
            "comparisons.rs",
            "products.rs",
            "fused.rs",
            "estimates.rs",
            "paired_sums.rs",
        ] {
            let _ = fs::remove_file(self.0.join(file));
        }
        let _ = fs::remove_file(
            self.0
                .join(format!("harness{}", std::env::consts::EXE_SUFFIX)),
        );
        let _ = fs::remove_dir(&self.0);
    }
}
