// SPDX-License-Identifier: GPL-3.0-or-later
use crate::loader::{DiscBoot, Dol, FirmwareMemory, ProgramMemory, initialize_firmware};
use std::ffi::c_int;
use std::io::{self, Write};
use std::slice;

type Copy = extern "C" fn(u32, *const u8, usize);

#[repr(C)]
struct ProgramHooks {
    copy: Copy,
    zero: extern "C" fn(u32, u32),
    verify: extern "C" fn(*const u8, usize),
}

impl ProgramMemory for &ProgramHooks {
    fn zero(&mut self, address: u32, length: u32) {
        (self.zero)(address, length);
    }

    fn copy(&mut self, address: u32, data: &[u8]) {
        (self.copy)(address, data.as_ptr(), data.len());
    }
}

#[repr(C)]
struct FirmwareHooks {
    copy: Copy,
    word: extern "C" fn(u32, u32),
    hardware: extern "C" fn(u32, u32, u32),
    settings_raw: extern "C" fn(*mut u8) -> c_int,
    pal_video: extern "C" fn(u8) -> c_int,
    ios_revision: extern "C" fn() -> u32,
}

impl FirmwareMemory for &FirmwareHooks {
    fn copy(&mut self, address: u32, data: &[u8]) {
        if !data.is_empty() {
            (self.copy)(address, data.as_ptr(), data.len());
        }
    }

    fn word(&mut self, address: u32, value: u32) {
        (self.word)(address, value);
    }

    fn hardware(&mut self, address: u32, value: u32, bytes: u32) {
        (self.hardware)(address, value, bytes);
    }

    fn settings_raw(&mut self, out: &mut [u8; 0x100]) -> bool {
        (self.settings_raw)(out.as_mut_ptr()) != 0
    }

    fn pal_video(&mut self, region: u8) -> bool {
        (self.pal_video)(region) != 0
    }

    fn ios_revision(&mut self) -> u32 {
        (self.ios_revision)()
    }
}

unsafe fn input<'a>(data: *const u8, size: usize) -> Option<&'a [u8]> {
    if size == 0 {
        Some(&[])
    } else if data.is_null() || size > isize::MAX as usize {
        None
    } else {
        // The caller supplies initialized, readable storage for the duration of the call.
        Some(unsafe { slice::from_raw_parts(data, size) })
    }
}

fn report(error: io::Error) -> c_int {
    let _ = writeln!(io::stderr(), "stop: {error}");
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_disc_boot(data: *const u8, bytes: usize, layout: *mut DiscBoot) -> c_int {
    let Some(header) = (unsafe { input(data, bytes) }) else {
        return 0;
    };
    if layout.is_null() {
        return 0;
    }
    match DiscBoot::from_header(header) {
        Ok(disc) => {
            // The caller supplies writable result storage disjoint from the header.
            unsafe { layout.write(disc) };
            1
        }
        Err(error) => report(error),
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_dol_size(data: *const u8, bytes: usize) -> usize {
    let Some(header) = (unsafe { input(data, bytes) }) else {
        return 0;
    };
    match Dol::program_bytes(header) {
        Ok(length) => length,
        Err(error) => report(error) as usize,
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_dol_load(
    data: *const u8,
    bytes: usize,
    hooks: *const ProgramHooks,
    entry: *mut u32,
) -> c_int {
    let Some((data, mut hooks)) = (unsafe { input(data, bytes).zip(hooks.as_ref()) }) else {
        return 0;
    };
    if entry.is_null() {
        return 0;
    }
    let dol = match Dol::parse(data) {
        Ok(dol) => dol,
        Err(error) => return report(error),
    };
    (hooks.verify)(dol.program().as_ptr(), dol.program().len());
    dol.load(&mut hooks);
    // The caller supplies writable result storage disjoint from the program.
    unsafe { entry.write(dol.entry()) };
    1
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_firmware_initialize(
    header: *const u8,
    header_bytes: usize,
    table: *const u8,
    table_bytes: usize,
    ios: u32,
    hooks: *const FirmwareHooks,
) -> c_int {
    let Some((header, (table, mut hooks))) =
        (unsafe { input(header, header_bytes).zip(input(table, table_bytes).zip(hooks.as_ref())) })
    else {
        return 0;
    };
    match initialize_firmware(&mut hooks, header, table, ios) {
        Ok(()) => 1,
        Err(error) => report(error),
    }
}
