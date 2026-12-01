use std::env;
use std::error::Error;
use std::fs;
use std::process::ExitCode;

fn run() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let [input, base, output] = arguments.as_slice() else {
        return Err("usage: wii-ppc-rust INPUT.bin HEX_CODE_BASE OUTPUT.rs".into());
    };
    let base = base.to_str().ok_or("code base must be hexadecimal")?;
    let base = base
        .strip_prefix("0x")
        .or_else(|| base.strip_prefix("0X"))
        .unwrap_or(base);
    let base = u32::from_str_radix(base, 16)?;
    let source = wii_ppc_rust::translate(&fs::read(input)?, base)?;
    fs::write(output, source)?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wii-ppc-rust: {error}");
            ExitCode::FAILURE
        }
    }
}
