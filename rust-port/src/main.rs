// SPDX-License-Identifier: GPL-3.0-or-later
use mp8_disc::{Disc, NATIVE};
use std::env;
use std::io;
use std::path::Path;
use std::process::ExitCode;

fn inspect(path: &Path) -> io::Result<()> {
    let disc = Disc::open(path)?;
    let mut id = [0; 6];
    disc.read_raw(0, &mut id)?;
    println!("Disc ID: {}", String::from_utf8_lossy(&id).escape_default());
    println!("Entries: {}", disc.entries().len());
    println!("Partition files: {}", disc.partition_count());
    for entry in disc.entries().iter().filter(|entry| entry.kind == NATIVE) {
        println!(
            "Native library: {} ({} bytes at 0x{:x})",
            String::from_utf8_lossy(entry.name()).escape_default(),
            entry.size,
            entry.image_offset,
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() == 1 && matches!(args[0].to_str(), Some("--help" | "-h")) {
        println!("Usage: mp8-disc inspect <image.wrd>");
        return ExitCode::SUCCESS;
    }
    let [command, path] = args.as_slice() else {
        eprintln!("Usage: mp8-disc inspect <image.wrd>");
        return ExitCode::from(2);
    };
    if command != "inspect" {
        eprintln!("Expected the inspect command.");
        return ExitCode::from(2);
    }
    match inspect(Path::new(path)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}: {error}", Path::new(path).display());
            ExitCode::FAILURE
        }
    }
}
