use std::fs;
use std::path::PathBuf;
use std::process::Command;

use wii_ppc_rust::{Error, translate};

const BASE: u32 = 0x8000_4000;

fn encode(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

fn d(opcode: u32, rt: u32, ra: u32, immediate: i16) -> u32 {
    opcode << 26 | rt << 21 | ra << 16 | u32::from(immediate as u16)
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

    for word in [d(37, 1, 0, -4), d(33, 1, 1, 4)] {
        assert_eq!(
            translate(&encode(&[word]), BASE),
            Err(Error::Unsupported {
                address: BASE,
                word
            })
        );
    }
    let system_call = 0x4400_0002;
    let instructions = encode(&[d(14, 3, 0, 1), system_call]);
    assert_eq!(
        translate(&instructions, BASE),
        Err(Error::Unsupported {
            address: BASE + 4,
            word: system_call
        }),
    );
}

#[test]
fn generated_rust_executes_a_synthetic_region() {
    let words = [
        d(14, 3, 0, -1),        // li r3,-1
        d(11, 8, 3, 1),         // cmpwi cr2,r3,1
        d(16, 12, 8, 8),        // blt cr2,+8
        d(14, 3, 0, 99),        // skipped
        d(14, 3, 3, 2),         // addi r3,r3,2
        d(36, 3, 4, 4),         // stw r3,4(r4)
        d(34, 5, 4, 7),         // lbz r5,7(r4)
        d(16, 16, 0, -12) & !3, // bdnz -12
        (18 << 26) | 16 | 1,    // bl +16
        d(14, 6, 3, 2),         // addi r6,r3,2
        (18 << 26) | 128,       // b +128, outside the region
        d(24, 0, 0, 0),         // nop
        d(28, 3, 3, 1),         // andi. r3,r3,1
        0x4e80_0020,            // blr
        d(37, 1, 1, -4),        // stwu r1,-4(r1), save the old SP
        d(43, 7, 4, 2),         // lhau r7,2(r4)
        d(45, 7, 4, 2),         // sthu r7,2(r4)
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

    let compiler = env!("CARGO_BIN_EXE_wii-ppc-rust");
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
use generated::{Exit, State, run};

fn main() {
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
    assert_eq!(run(&mut state, &mut ram, 0x90001000, 3), Exit::Outside(0x80004044));
    assert_eq!(&ram[..4], &0x90001004u32.to_be_bytes());
    assert_eq!(state.r[1], 0x90001000);
    assert_eq!(state.r[4], 0x90001008);
    assert_eq!(state.r[7], 0xffff8001);
    assert_eq!(&ram[8..], &[0x80, 1]);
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
        for file in ["generated.rs", "harness.rs", "fixture.dol"] {
            let _ = fs::remove_file(self.0.join(file));
        }
        let _ = fs::remove_file(
            self.0
                .join(format!("harness{}", std::env::consts::EXE_SUFFIX)),
        );
        let _ = fs::remove_dir(&self.0);
    }
}
