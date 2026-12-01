// SPDX-License-Identifier: GPL-3.0-or-later
//! Byte-oriented INI parsing for Wii Recomp controller and host settings.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

const LINE_BYTES: usize = 512;
const SECTION_BYTES: usize = 64;
const PART_BYTES: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub struct Error {
    pub line: usize,
    pub message: &'static [u8],
}

fn trim(mut text: &[u8]) -> &[u8] {
    let space = |&byte: &u8| matches!(byte, b' ' | 9..=13);
    while text.first().is_some_and(space) {
        text = &text[1..];
    }
    while text.last().is_some_and(space) {
        text = &text[..text.len() - 1];
    }
    text
}

pub fn parse(
    text: &[u8],
    mut on_key: impl FnMut(&[u8], &[u8], &[u8]) -> bool,
) -> Result<(), Error> {
    let mut section: &[u8] = b"";
    for (number, line) in text.split(|&byte| byte == b'\n').enumerate() {
        let error = |message| Error {
            line: number + 1,
            message,
        };
        if line.len() >= LINE_BYTES {
            return Err(error(b"the line is longer than 511 characters"));
        }
        let content = trim(line.split(|&byte| byte == b'#').next().unwrap_or_default());
        if content.is_empty() {
            continue;
        }
        if content[0] == b'[' {
            let Some(close) = content.iter().position(|&byte| byte == b']') else {
                return Err(error(b"a section is written [name]"));
            };
            if !trim(&content[close + 1..]).is_empty() {
                return Err(error(b"a section is written [name]"));
            }
            section = trim(&content[1..close]);
            if section.is_empty() || section.len() >= SECTION_BYTES {
                return Err(error(b"a section needs a name"));
            }
            continue;
        }
        let Some(equals) = content.iter().position(|&byte| byte == b'=') else {
            return Err(error(b"a setting is written name = value"));
        };
        let key = trim(&content[..equals]);
        if key.is_empty() {
            return Err(error(b"a setting needs a name before its ="));
        }
        if !on_key(section, key, trim(&content[equals + 1..])) {
            return Err(error(b"not a setting this file has"));
        }
    }
    Ok(())
}

pub fn list(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value.split(|&byte| byte == b',').filter_map(|part| {
        let part = trim(&part[..part.len().min(LINE_BYTES - 1)]);
        (!part.is_empty()).then_some(&part[..part.len().min(PART_BYTES - 1)])
    })
}

type SettingsKey = extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_char,
    usize,
) -> c_int;

fn terminated<const N: usize>(text: &[u8]) -> [u8; N] {
    let mut buf = [0; N];
    buf[..text.len()].copy_from_slice(text);
    buf
}

#[unsafe(no_mangle)]
unsafe extern "C" fn settings_parse(
    text: *const c_char,
    on_key: Option<SettingsKey>,
    context: *mut c_void,
    error: *mut c_char,
    error_bytes: usize,
) -> c_int {
    let Some(on_key) = on_key else { return 1 };
    if text.is_null() {
        return 1;
    }
    // The host provides a readable, NUL-terminated input string.
    let text = unsafe { CStr::from_ptr(text) }.to_bytes();
    let mut reason = [0_u8; 256];
    let problem = parse(text, |section, key, value| {
        let section = terminated::<SECTION_BYTES>(section);
        let key = terminated::<LINE_BYTES>(key);
        let value = terminated::<LINE_BYTES>(value);
        reason.fill(0);
        let accepted = on_key(
            context,
            section.as_ptr().cast(),
            key.as_ptr().cast(),
            value.as_ptr().cast(),
            reason.as_mut_ptr().cast(),
            reason.len(),
        ) != 0;
        if accepted {
            reason[0] = 0;
        }
        accepted
    });
    match problem {
        Ok(()) => 0,
        Err(problem) => {
            if !error.is_null() && error_bytes != 0 {
                let message = if reason[0] == 0 {
                    problem.message
                } else {
                    let end = reason
                        .iter()
                        .position(|&byte| byte == 0)
                        .unwrap_or(reason.len());
                    &reason[..end]
                };
                let count = message.len().min(error_bytes - 1);
                // The host owns the output buffer, which has error_bytes writable bytes.
                unsafe {
                    ptr::copy_nonoverlapping(message.as_ptr(), error.cast(), count);
                    error.add(count).write(0);
                }
            }
            c_int::try_from(problem.line).unwrap_or(c_int::MAX)
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn settings_list(
    value: *const c_char,
    parts: *mut [u8; PART_BYTES],
    most: c_int,
) -> c_int {
    if value.is_null() || most < 0 {
        return -1;
    }
    // The host provides a readable, NUL-terminated input string.
    let value = unsafe { CStr::from_ptr(value) }.to_bytes();
    let mut count = 0;
    for part in list(value) {
        if count == most || parts.is_null() {
            return -1;
        }
        // The host provides most writable arrays of PART_BYTES bytes.
        unsafe {
            let slot = parts.add(count as usize).cast::<u8>();
            ptr::copy_nonoverlapping(part.as_ptr(), slot, part.len());
            slot.add(part.len()).write(0);
        }
        count += 1;
    }
    count
}
