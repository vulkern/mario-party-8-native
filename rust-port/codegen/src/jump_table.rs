//! Absolute target tables emitted for switch dispatch and constructor lists.

use mp8_disc::loader::Dol;

use crate::branch_target;

pub(crate) fn constructor_targets(dol: &Dol<'_>, call: u32) -> Option<Vec<u32>> {
    let start = call.checked_sub(16)?;
    let mut words = dol.text_range(start, 36).ok()?.chunks_exact(4).map(word);
    let [
        high,
        low,
        entry,
        counter,
        jump,
        increment,
        load,
        compare,
        guard,
    ] = std::array::from_fn(|_| words.next().unwrap());
    let cursor = rs(high);
    let function = rs(load);

    // lis/addi initialize the cursor, then branch ahead to the first load.
    // Each non-null entry is called and the cursor advances by one word.
    if high >> 26 != 15
        || ra(high) != 0
        || cursor == 0
        || function == cursor
        || low >> 26 != 14
        || rs(low) != cursor
        || ra(low) != cursor
        || entry != 0x4800_0010
        || counter & 0xfc1f_ffff != 0x7c09_03a6
        || rs(counter) != function
        || jump != 0x4e80_0421
        || increment != (14 << 26) | (cursor << 21) | (cursor << 16) | 4
        || load >> 26 != 32
        || ra(load) != cursor
        || load as u16 != 0
        || compare != (11 << 26) | (function << 16)
        || guard != 0x4082_ffec
    {
        return None;
    }

    let table = (high << 16).wrapping_add(low as i16 as i32 as u32);
    if table & 3 != 0 {
        return None;
    }
    let mut targets = Vec::new();
    for index in 0..1024 {
        // Read the entire prefix so the list cannot cross a section boundary.
        let offset = index * 4;
        let bytes = dol.data_range(table, offset + 4).ok()?;
        let target = word(&bytes[offset..]);
        if target == 0 {
            return Some(targets);
        }
        dol.text_range(target, 4).ok()?;
        targets.push(target);
    }
    None
}

pub(crate) fn targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let guard_address = branch.checked_sub(6 * 4)?;
    let mut words = dol
        .text_range(guard_address, 7 * 4)
        .ok()?
        .chunks_exact(4)
        .map(word);
    let [guard, mut high, mut scale, mut low, load, counter, jump] =
        std::array::from_fn(|_| words.next().unwrap());

    // cmplwi index, max; bgt default. Only the fall-through uses the table.
    let (start, compare) = switch_compare(dol, guard_address)?;
    let field = (compare >> 23) & 7;
    if jump & !1 != 0x4e80_0420
        || compare >> 26 != 10
        || compare & 0x0060_0000 != 0
        || guard >> 26 != 16
        || rs(guard) != 12
        || ra(guard) != 4 * field + 1
        || guard & 3 != 0
    {
        return None;
    }
    let default = branch_target(guard_address, guard, 0xfffc, 16);
    if (start..=branch).contains(&default) {
        return None;
    }

    // Some schedules put the independent index scaling before the table base
    // or after its low half. The register flow below verifies the resulting
    // load regardless of that ordering.
    let scale_first = high >> 26 == 21;
    if scale_first {
        std::mem::swap(&mut high, &mut scale);
    } else if low >> 26 == 21 {
        std::mem::swap(&mut low, &mut scale);
    }
    if high >> 26 != 15
        || ra(high) != 0
        || low >> 26 != 14
        || ra(low) != rs(high)
        || rs(low) != rs(high)
        || scale >> 26 != 21
        || scale & 0x7ff != 0x03a
        || rb(scale) != 2
        || rs(scale) != ra(compare)
        || ra(scale) == rs(high)
        || rs(high) == 0
        || (ra(compare) == rs(high) && !scale_first)
        || load >> 26 != 31
        || load & 0x7ff != 23 << 1
        || ra(load) == 0
        || !((ra(load) == rs(high) && rb(load) == ra(scale))
            || (ra(load) == ra(scale) && rb(load) == rs(high)))
        || counter & 0xfc1f_ffff != 0x7c09_03a6
        || rs(counter) != rs(load)
    {
        return None;
    }

    let table = (high << 16).wrapping_add(low as i16 as i32 as u32);
    if table & 3 != 0 {
        return None;
    }
    let entries = usize::from(compare as u16) + 1;
    let bytes = dol.data_range(table, entries * 4).ok()?;
    bytes
        .chunks_exact(4)
        .map(|bytes| {
            let target = word(bytes);
            dol.text_range(target, 4).ok()?;
            Some(target)
        })
        .collect()
}

fn switch_compare(dol: &Dol<'_>, guard: u32) -> Option<(u32, u32)> {
    let mut assigned = 0u32;
    for distance in 1..=4 {
        let address = guard.checked_sub(distance * 4)?;
        let instruction = word(dol.text_range(address, 4).ok()?);
        match instruction >> 26 {
            10 if assigned & (1 << ra(instruction)) == 0 => return Some((address, instruction)),
            // A compiler can initialize independent locals between cmplwi and bgt.
            14 if ra(instruction) == 0 => assigned |= 1 << rs(instruction),
            _ => return None,
        }
    }
    None
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn rs(word: u32) -> u32 {
    (word >> 21) & 31
}

fn ra(word: u32) -> u32 {
    (word >> 16) & 31
}

fn rb(word: u32) -> u32 {
    (word >> 11) & 31
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: u32 = 0x8000_4000;
    const TABLE: u32 = 0x8001_8040;
    const WORDS: [u32; 11] = [
        0x2800_0001, // cmplwi r0,1
        0x4181_0024, // bgt default
        0x3c60_8002, // lis r3,0x8002
        0x5400_103a, // slwi r0,r0,2
        0x3863_8040, // addi r3,r3,-32704
        0x7c63_002e, // lwzx r3,r3,r0
        0x7c69_03a6, // mtctr r3
        0x4e80_0420, // bctr
        0x4e80_0020, // first case
        0x4e80_0020, // second case
        0x4e80_0020, // default
    ];

    fn image(words: &[u32], entries: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0; 0x100];
        let text_bytes = words.len() as u32 * 4;
        for (offset, value) in [
            (0x00, 0x100),
            (0x1c, 0x100 + text_bytes),
            (0x48, TEXT),
            (0x64, TABLE),
            (0x90, text_bytes),
            (0xac, entries.len() as u32 * 4),
            (0xe0, TEXT),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        bytes.extend(
            words
                .iter()
                .chain(entries)
                .flat_map(|word| word.to_be_bytes()),
        );
        bytes
    }

    #[test]
    fn discovers_bounded_targets_and_checks_register_flow() {
        let entries = [TEXT + 32, TEXT + 36];
        for schedule in [[2, 3, 4], [3, 2, 4], [2, 4, 3]] {
            let mut words = WORDS;
            for (slot, original) in schedule.into_iter().enumerate() {
                words[slot + 2] = WORDS[original];
            }
            let bytes = image(&words, &entries);
            let dol = Dol::parse(&bytes).unwrap();
            assert_eq!(targets(&dol, TEXT + 28), Some(entries.to_vec()));
            let translated = crate::translate_dol(&dol, &[]).unwrap();
            assert!(translated.contains("0x80004020 =>"));
            assert!(translated.contains("0x80004024 =>"));
        }

        // A mismatched range guard, a stale base and a non-text target must
        // not create executable entry points.
        for (slot, opcode) in [(1, 0x4182_0024), (3, 0x5460_103a), (6, 0x7c08_03a6)] {
            let mut words = WORDS;
            words[slot] = opcode;
            let bytes = image(&words, &entries);
            assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 28).is_none());
        }
        let bytes = image(&WORDS, &[entries[0], TABLE]);
        assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 28).is_none());
        let mut words = WORDS;
        words[0] = 0x2800_0002; // table size must fit the initialized data section
        let bytes = image(&words, &entries);
        assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 28).is_none());
    }

    #[test]
    fn discovers_switch_after_independent_local_initializers() {
        let mut words = WORDS.to_vec();
        words.splice(1..1, [0x3960_0000, 0x3980_0000, 0x3940_0005]);
        let entries = [TEXT + 44, TEXT + 48];
        let bytes = image(&words, &entries);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 40), Some(entries.to_vec()));
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x8000402c =>"));
        assert!(translated.contains("0x80004030 =>"));

        words[2] = 0x3800_0000; // Replacing r0 invalidates the range check.
        let bytes = image(&words, &entries);
        assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 40).is_none());
    }

    #[test]
    fn discovers_constructor_list_until_the_first_null() {
        let words = [
            0x3d60_8002, // lis r11,0x8002
            0x396b_8040, // addi r11,r11,-32704
            0x4800_0010, // b to the initial load
            0x7d29_03a6, // mtctr r9
            0x4e80_0421, // bctrl
            0x396b_0004, // addi r11,r11,4
            0x812b_0000, // lwz r9,0(r11)
            0x2c09_0000, // cmpwi r9,0
            0x4082_ffec, // bne to mtctr
            0x4e80_0020, // runner returns
            0x3860_0001,
            0x4e80_0020, // first constructor
            0x3860_0002,
            0x4e80_0020, // second constructor
            0x3860_0003,
            0x4e80_0020, // not part of the list
        ];
        let entries = [TEXT + 40, TEXT + 48, 0, TEXT + 56];
        let bytes = image(&words, &entries);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(
            constructor_targets(&dol, TEXT + 16),
            Some(entries[..2].to_vec())
        );
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x80004028 =>"));
        assert!(translated.contains("0x80004030 =>"));
        assert!(!translated.contains("0x80004038 =>"));

        for entries in [&entries[..2], &[TEXT + 40, TABLE, 0][..]] {
            let bytes = image(&words, entries);
            assert!(constructor_targets(&Dol::parse(&bytes).unwrap(), TEXT + 16).is_none());
        }
        let mut false_runner = words;
        false_runner[5] = 0x396b_0008; // stride no longer matches the table
        let bytes = image(&false_runner, &entries);
        assert!(constructor_targets(&Dol::parse(&bytes).unwrap(), TEXT + 16).is_none());
    }
}
