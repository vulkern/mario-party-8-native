// SPDX-License-Identifier: GPL-3.0-or-later
//! C boundary for the opt-in runtime build. See include/mp8_disc.h.

use crate::Disc;
use std::ffi::{CStr, c_char, c_int};
use std::fs::File;
use std::io;
use std::ptr;
use std::slice;

type WrdDisc = Disc<File>;

#[repr(C)]
pub struct Span {
    offset: u64,
    size: u64,
}

#[cfg(windows)]
#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_open_windows(path: *const u16, units: usize) -> *mut WrdDisc {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    if path.is_null() || units > isize::MAX as usize / 2 {
        return ptr::null_mut();
    }
    // The caller provides a UTF-16 buffer of exactly units elements.
    let path = OsString::from_wide(unsafe { slice::from_raw_parts(path, units) });
    match Disc::open(&path) {
        Ok(disc) => Box::into_raw(Box::new(disc)),
        Err(error) => {
            use std::io::Write;
            let _ = writeln!(
                io::stderr(),
                "Rust disc reader: {}: {error}",
                path.to_string_lossy()
            );
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_close(disc: *mut WrdDisc) {
    if !disc.is_null() {
        // The caller relinquishes the unique handle returned by open.
        drop(unsafe { Box::from_raw(disc) });
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_partition_count(disc: *const WrdDisc) -> usize {
    // The handle, if present, remains live for this call.
    unsafe { disc.as_ref() }.map_or(0, Disc::partition_count)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_entry(
    disc: *const WrdDisc,
    kind: u32,
    name: *const c_char,
    result: *mut Span,
) -> c_int {
    let Some(disc) = (unsafe { disc.as_ref() }) else {
        return 0;
    };
    let name = if name.is_null() {
        None
    } else {
        // Optional name is NUL-terminated and remains live for this call.
        Some(unsafe { CStr::from_ptr(name) }.to_bytes())
    };
    let Some(entry) = disc.entry(kind, name) else {
        return 0;
    };
    if result.is_null() {
        return 0;
    }
    // The caller provides writable storage distinct from the handle.
    unsafe {
        result.write(Span {
            offset: entry.image_offset,
            size: entry.size,
        })
    };
    1
}

unsafe fn read(
    disc: *mut WrdDisc,
    offset: u64,
    bytes: usize,
    out: *mut u8,
    read: impl FnOnce(&mut WrdDisc, u64, &mut [u8]) -> io::Result<()>,
) -> c_int {
    let Some(disc) = (unsafe { disc.as_mut() }) else {
        return 0;
    };
    let out = if bytes == 0 {
        &mut []
    } else if out.is_null() || bytes > isize::MAX as usize {
        return 0;
    } else {
        // The caller provides writable storage distinct from the handle.
        unsafe { slice::from_raw_parts_mut(out, bytes) }
    };
    c_int::from(read(disc, offset, out).is_ok())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_read_partition(
    disc: *mut WrdDisc,
    offset: u64,
    bytes: usize,
    out: *mut u8,
) -> c_int {
    unsafe { read(disc, offset, bytes, out, Disc::read_partition) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_read_image(
    disc: *mut WrdDisc,
    offset: u64,
    bytes: usize,
    out: *mut u8,
) -> c_int {
    unsafe { read(disc, offset, bytes, out, Disc::read_image) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mp8_wrd_read_raw(
    disc: *mut WrdDisc,
    offset: u64,
    bytes: usize,
    out: *mut u8,
) -> c_int {
    unsafe {
        read(disc, offset, bytes, out, |disc, at, buf| {
            disc.read_raw(at, buf)
        })
    }
}
