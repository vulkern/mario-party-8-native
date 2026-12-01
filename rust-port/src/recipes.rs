// SPDX-License-Identifier: GPL-3.0-or-later
//! Wii Recomp shader recipe files, shared by a title's local cache and disc image.

use std::ffi::c_int;
use std::num::NonZeroU32;
use std::{ptr, slice};

pub const HEADER_SIZE: usize = 32;
const VERSION: u32 = 1;

#[derive(Clone, Copy)]
pub struct RecipeLayout {
    record_bytes: NonZeroU32,
    title_high: u32,
    title_low: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub enum RecipeError {
    IncompatibleHeader,
    TornRecord,
}

impl RecipeLayout {
    pub const fn new(record_bytes: NonZeroU32, title_high: u32, title_low: u32) -> Self {
        Self {
            record_bytes,
            title_high,
            title_low,
        }
    }

    pub fn header(self) -> [u8; HEADER_SIZE] {
        let mut header = [0; HEADER_SIZE];
        header[..4].copy_from_slice(b"WRSR");
        for (field, value) in header[4..].chunks_exact_mut(4).zip([
            VERSION,
            self.record_bytes.get(),
            self.title_high,
            self.title_low,
        ]) {
            field.copy_from_slice(&value.to_le_bytes());
        }
        header
    }

    /// Visit each complete record and return the number accepted by the visitor.
    ///
    /// Complete records in a file with a torn tail are still visited. The caller
    /// can then rewrite that file without losing the preceding records.
    pub fn read(
        self,
        data: &[u8],
        mut keep: impl FnMut(&[u8]) -> bool,
    ) -> Result<usize, RecipeError> {
        let body = data
            .strip_prefix(self.header().as_slice())
            .ok_or(RecipeError::IncompatibleHeader)?;
        let records = body.chunks_exact(self.record_bytes.get() as usize);
        let torn = !records.remainder().is_empty();
        let accepted = records.filter(|record| keep(record)).count();
        if torn {
            Err(RecipeError::TornRecord)
        } else {
            Ok(accepted)
        }
    }
}

type KeepRecord = extern "C" fn(*const u8) -> c_int;

#[unsafe(no_mangle)]
unsafe extern "C" fn wii_shader_recipes_read(
    data: *const u8,
    bytes: usize,
    record_bytes: u32,
    title_high: u32,
    title_low: u32,
    keep: Option<KeepRecord>,
) -> c_int {
    let (Some(record_bytes), Some(keep)) = (NonZeroU32::new(record_bytes), keep) else {
        return -1;
    };
    if data.is_null() || !(HEADER_SIZE..=isize::MAX as usize).contains(&bytes) {
        return -1;
    }
    // The host provides bytes readable until the synchronous visitor returns.
    let data = unsafe { slice::from_raw_parts(data, bytes) };
    RecipeLayout::new(record_bytes, title_high, title_low)
        .read(data, |record| keep(record.as_ptr()) != 0)
        .ok()
        .and_then(|count| c_int::try_from(count).ok())
        .unwrap_or(-1)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn wii_shader_recipes_header(
    out: *mut u8,
    record_bytes: u32,
    title_high: u32,
    title_low: u32,
) -> c_int {
    let Some(record_bytes) = NonZeroU32::new(record_bytes) else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let header = RecipeLayout::new(record_bytes, title_high, title_low).header();
    // The host provides 32 writable bytes.
    unsafe { ptr::copy_nonoverlapping(header.as_ptr(), out, HEADER_SIZE) };
    1
}
