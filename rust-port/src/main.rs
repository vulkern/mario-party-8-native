// SPDX-License-Identifier: GPL-3.0-or-later
use mp8_disc::{Disc, NATIVE};
use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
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

struct CountedFile {
    file: File,
    calls: usize,
    bytes: u64,
}

impl Read for CountedFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read(out)?;
        self.calls += 1;
        self.bytes += count as u64;
        Ok(count)
    }
}

impl Seek for CountedFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

fn replay(image: &Path, log: &Path, cache: bool) -> io::Result<()> {
    let mut disc = Disc::from_reader(CountedFile {
        file: File::open(image)?,
        calls: 0,
        bytes: 0,
    })?;
    if cache {
        disc = disc.with_partition_cache();
    }
    let mut requested = 0;
    let mut buffer = Vec::new();
    let mut digest = 14695981039346656037_u64;
    for line in BufReader::new(File::open(log)?).lines() {
        let line = line?;
        let Some(request) = line.strip_prefix("disc read ") else {
            continue;
        };
        let mut fields = request.split_whitespace();
        let pair = fields
            .next()
            .zip(fields.next())
            .and_then(|(offset, size)| {
                Some((
                    u64::from_str_radix(offset, 16).ok()?,
                    usize::from_str_radix(size, 16).ok()?,
                ))
            })
            .filter(|(_, size)| *size <= 64 * 1024 * 1024);
        let Some((offset, size)) = pair else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid trace line: {line}"),
            ));
        };
        buffer.resize(size, 0);
        disc.read_partition(offset, &mut buffer)?;
        for &byte in &buffer {
            digest = (digest ^ u64::from(byte)).wrapping_mul(1099511628211);
        }
        requested += 1;
    }
    if requested == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trace contains no disc reads",
        ));
    }
    let file = disc.into_reader();
    println!(
        "{requested} guest requests, {} file reads, {} file bytes, digest {digest:016x}",
        file.calls, file.bytes
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let usage = "Usage: mp8-disc inspect <image.wrd> | replay <image.wrd> <runtime.log> [--cache]";
    if args.len() == 1 && matches!(args[0].to_str(), Some("--help" | "-h")) {
        println!("{usage}");
        return ExitCode::SUCCESS;
    }
    let result = match args.as_slice() {
        [command, image] if command == "inspect" => inspect(Path::new(image)),
        [command, image, log] if command == "replay" => {
            replay(Path::new(image), Path::new(log), false)
        }
        [command, image, log, flag] if command == "replay" && flag == "--cache" => {
            replay(Path::new(image), Path::new(log), true)
        }
        _ => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mp8-disc: {error}");
            ExitCode::FAILURE
        }
    }
}
