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
        [mode, input, output, options @ ..]
            if mode == "--dol-linked-text" || mode == "--dol-all-text-linked-text" =>
        {
            let image = fs::read(input)?;
            let dol = Dol::parse(&image)?;
            let root_count = options.iter().position(|argument| argument == "--section")
                .ok_or("linked text requires --section HEX_ADDRESS FILE.bin")?;
            let (roots, sections) = options.split_at(root_count);
            let roots = roots.iter().map(|root| address(root)).collect::<Result<Vec<_>, _>>()?;
            let mut loaded = Vec::new();
            for arguments in sections.chunks(3) {
                let [flag, base, path] = arguments else {
                    return Err("expected --section HEX_ADDRESS FILE.bin".into());
                };
                if flag != "--section" {
                    return Err("expected --section before each linked text address".into());
                }
                loaded.push((address(base)?, fs::read(path)?));
            }
            let sections: Vec<_> = loaded.iter().map(|(base, bytes)| (*base, bytes.as_slice())).collect();
            let source = if mode == "--dol-all-text-linked-text" {
                wii_ppc_rust::translate_dol_all_text_linked_text(&dol, &roots, &sections)?
            } else {
                wii_ppc_rust::translate_dol_linked_text(&dol, &roots, &sections)?
            };
            (source, output)
        }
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
        _ => return Err("usage: wii-ppc-rust INPUT.bin HEX_CODE_BASE OUTPUT.rs | --dol INPUT.dol <entry|HEX_ADDRESS> BYTES OUTPUT.rs | <--dol-entry|--dol-all-text> INPUT.dol OUTPUT.rs [HEX_ROOT ...] | <--dol-linked-text|--dol-all-text-linked-text> INPUT.dol OUTPUT.rs [HEX_ROOT ...] --section HEX_ADDRESS FILE.bin [...]".into()),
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
