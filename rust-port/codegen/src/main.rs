use std::env;
use std::error::Error;
use std::fs;
use std::process::ExitCode;

use mp8_disc::loader::Dol;

fn address(text: &std::ffi::OsStr) -> Result<u32, Box<dyn Error>> {
    let text = text.to_str().ok_or("code base must be hexadecimal")?;
    let value = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    Ok(u32::from_str_radix(value, 16)?)
}

fn run() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let (source, output) = match arguments.as_slice() {
        [mode, input, output, roots @ ..] if mode == "--dol-entry" || mode == "--dol-all-text" => {
            let image = fs::read(input)?;
            let dol = Dol::parse(&image)?;
            let roots = roots.iter().map(|root| address(root)).collect::<Result<Vec<_>, _>>()?;
            let source = if mode == "--dol-all-text" {
                wii_ppc_rust::translate_dol_all_text(&dol, &roots)?
            } else {
                wii_ppc_rust::translate_dol(&dol, &roots)?
            };
            (source, output)
        }
        [mode, input, base, size, output] if mode == "--dol" => {
            let image = fs::read(input)?;
            let dol = Dol::parse(&image)?;
            let base = if base == "entry" { dol.entry() } else { address(base)? };
            let size: usize = size.to_str().ok_or("byte count must be decimal")?.parse()?;
            (wii_ppc_rust::translate(dol.text_range(base, size)?, base)?, output)
        }
        [input, base, output] => (wii_ppc_rust::translate(&fs::read(input)?, address(base)?)?, output),
        _ => return Err("usage: wii-ppc-rust INPUT.bin HEX_CODE_BASE OUTPUT.rs | --dol INPUT.dol <entry|HEX_ADDRESS> BYTES OUTPUT.rs | <--dol-entry|--dol-all-text> INPUT.dol OUTPUT.rs [HEX_ROOT ...]".into()),
    };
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
