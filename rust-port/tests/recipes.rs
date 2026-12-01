// SPDX-License-Identifier: GPL-3.0-or-later

use mp8_disc::recipes::{RecipeError, RecipeLayout};
use std::collections::HashSet;
use std::num::NonZeroU32;

const LAYOUT: RecipeLayout =
    RecipeLayout::new(NonZeroU32::new(3).unwrap(), 0x0001_0000, 0x524d_3850);
const EXPECTED_HEADER: [u8; 32] =
    *b"WRSR\x01\0\0\0\x03\0\0\0\0\0\x01\0P8MR\0\0\0\0\0\0\0\0\0\0\0\0";

#[test]
fn reads_exact_layout_and_counts_records_accepted_by_the_host() {
    assert_eq!(LAYOUT.header(), EXPECTED_HEADER);
    assert_eq!(LAYOUT.read(&EXPECTED_HEADER, |_| panic!()), Ok(0));
    let mut data = EXPECTED_HEADER.to_vec();
    data.extend_from_slice(b"oneone123");
    let mut seen = HashSet::new();
    assert_eq!(
        LAYOUT.read(&data, |record| seen.insert(record.to_vec())),
        Ok(2)
    );
    assert_eq!(seen, HashSet::from([b"one".to_vec(), b"123".to_vec()]));
}

#[test]
fn rejects_short_and_mismatching_headers_without_visiting_records() {
    for length in 0..EXPECTED_HEADER.len() {
        assert_eq!(
            LAYOUT.read(&EXPECTED_HEADER[..length], |_| panic!()),
            Err(RecipeError::IncompatibleHeader),
        );
    }
    // Catch mismatches in the magic, version, recipe width, title and reserved fields.
    for offset in [0, 4, 8, 12, 16, 20, 31] {
        let mut data = EXPECTED_HEADER.to_vec();
        data[offset] ^= 1;
        data.extend_from_slice(b"abc");
        assert_eq!(
            LAYOUT.read(&data, |_| panic!()),
            Err(RecipeError::IncompatibleHeader),
        );
    }
}

#[test]
fn preserves_good_records_before_a_torn_tail_and_marks_for_rewrite() {
    let mut data = EXPECTED_HEADER.to_vec();
    data.extend_from_slice(b"abcxyzab");
    let mut records = Vec::new();
    assert_eq!(
        LAYOUT.read(&data, |record| {
            records.push(record.to_vec());
            true
        }),
        Err(RecipeError::TornRecord),
    );
    assert_eq!(records, [b"abc".to_vec(), b"xyz".to_vec()]);
}
