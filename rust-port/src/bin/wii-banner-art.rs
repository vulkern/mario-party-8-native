// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use mp8_disc::wii_banner::{MAX_OPENING_BYTES, MP8_WORDMARK, extract_banner_texture};

fn extract(input: &Path, output: &Path) -> io::Result<(usize, usize)> {
    let mut opening = Vec::new();
    File::open(input)?
        .take(MAX_OPENING_BYTES as u64 + 1)
        .read_to_end(&mut opening)?;
    let image = extract_banner_texture(&opening, MP8_WORDMARK)?;
    let mut file = BufWriter::new(File::create_new(output)?);
    image.write_bmp(&mut file)?;
    file.flush()?;
    Ok(image.dimensions())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--help" {
        println!("Usage: wii-banner-art <opening.bnr> <wordmark.bmp>");
        return ExitCode::SUCCESS;
    }
    let [input, output] = args.as_slice() else {
        eprintln!("Usage: wii-banner-art <opening.bnr> <wordmark.bmp>");
        return ExitCode::from(2);
    };
    match extract(input.as_ref(), output.as_ref()) {
        Ok((width, height)) => {
            println!("Extracted {width} × {height} Wii banner artwork.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Wii banner extraction failed: {error}");
            ExitCode::FAILURE
        }
    }
}
