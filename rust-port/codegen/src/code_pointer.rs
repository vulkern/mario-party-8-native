//! Discover text addresses loaded as constants, including callbacks.

use mp8_disc::loader::Dol;

/// Recover the two EABI small-data anchors from straight-line startup code.
pub(crate) fn small_data_anchors(dol: &Dol<'_>) -> Option<[u32; 2]> {
    let entry = dol.entry();
    let first = text_word(dol, entry)?;
    let setup = (first >> 26 == 18 && first & 1 != 0)
        .then(|| crate::branch_target(entry, first, 0x03ff_fffc, 26));
    std::iter::once(entry)
        .chain(setup)
        .find_map(|start| scan_startup_anchors(dol, start))
}

fn scan_startup_anchors(dol: &Dol<'_>, start: u32) -> Option<[u32; 2]> {
    let mut anchors = [None; 2];
    for offset in (0..256).step_by(4) {
        let pc = start.checked_add(offset)?;
        let word = text_word(dol, pc)?;
        if matches!(word >> 26, 16 | 18 | 19) {
            break;
        }
        let register = (word >> 21) & 31;
        let slot = match register {
            2 => 0,
            13 => 1,
            _ => continue,
        };
        if word >> 26 == 15 && word & 0x001f_0000 == 0 {
            let low = text_word(dol, pc.checked_add(4)?)?;
            if (low >> 21) & 31 == register && (low >> 16) & 31 == register {
                let upper = word << 16;
                anchors[slot] = match low >> 26 {
                    14 => Some(upper.wrapping_add(low as i16 as i32 as u32)),
                    24 => Some(upper | u32::from(low as u16)),
                    _ => None,
                };
            }
        }
        if let [Some(constant), Some(writable)] = anchors {
            return Some([constant, writable]);
        }
    }
    None
}

pub(crate) fn small_data_targets(
    dol: &Dol<'_>,
    address: u32,
    word: u32,
    anchors: [u32; 2],
) -> Option<Vec<u32>> {
    let destination = (word >> 21) & 31;
    let base = (word >> 16) & 31;
    let slot = match base {
        2 => 0,
        13 => 1,
        _ => return None,
    };
    let table = anchors[slot].wrapping_add(word as i16 as i32 as u32);
    if table & 3 != 0 || dol.data_range(table, 8).is_err() {
        return None;
    }
    if let Some(methods) = virtual_methods(dol, table).or_else(|| method_run(dol, table, 0, false))
        && stores_table_pointer(dol, address, destination, TablePlacement::Object)
    {
        return Some(methods);
    }

    let descriptor = dol.data_range(table, 8).ok()?;
    let first = u32::from_be_bytes(descriptor[..4].try_into().ok()?);
    let second = u32::from_be_bytes(descriptor[4..].try_into().ok()?);
    let functions = [first, second];
    if first == 0
        || functions
            .iter()
            .any(|&pc| pc != 0 && (pc & 3 != 0 || dol.text_range(pc, 4).is_err()))
        || !passes_to_indexed_registrar(dol, address, destination)
    {
        return None;
    }
    Some(functions.into_iter().filter(|&pc| pc != 0).collect())
}

fn passes_to_indexed_registrar(dol: &Dol<'_>, materialized: u32, argument: u32) -> bool {
    if !(3..=10).contains(&argument) {
        return false;
    }
    let Some((call, branch)) = materialized
        .checked_add(4)
        .and_then(|pc| text_word(dol, pc).map(|word| (pc, word)))
        .filter(|(_, word)| word >> 26 == 18 && word & 1 != 0)
    else {
        return false;
    };
    let target = crate::branch_target(call, branch, 0x03ff_fffc, 26);
    let [
        Some(upper),
        Some(scale),
        Some(lower),
        Some(store),
        Some(0x4e80_0020),
    ] = [0, 4, 8, 12, 16]
        .map(|offset| target.checked_add(offset).and_then(|pc| text_word(dol, pc)))
    else {
        return false;
    };
    // A leaf can save the descriptor argument in a global table by scaling a
    // separate argument to word offsets, forming the base, and doing stwx.
    let base = (upper >> 21) & 31;
    let index = (scale >> 16) & 31;
    let index_argument = (scale >> 21) & 31;
    base != 0
        && base != argument
        && upper >> 26 == 15
        && (upper >> 16) & 31 == 0
        && scale >> 26 == 21
        && (scale >> 11) & 31 == 2
        && (3..=10).contains(&index_argument)
        && index_argument != argument
        && index_argument != base
        && index != argument
        && index != base
        && lower >> 26 == 14
        && (lower >> 21) & 31 == base
        && (lower >> 16) & 31 == base
        && store >> 26 == 31
        && (store >> 1) & 1023 == 151
        && (store >> 21) & 31 == argument
        && (store >> 16) & 31 == base
        && (store >> 11) & 31 == index
}

pub(crate) fn targets(dol: &Dol<'_>, address: u32, high: u32) -> Vec<u32> {
    let register = (high >> 21) & 31;
    if high & 0x001f_0000 != 0 || register == 0 {
        return Vec::new();
    }

    // On this CPU a signed low half uses the adjusted upper half. The
    // unsigned form combines the halves with OR. Stop on register changes
    // and instructions whose control flow or writes are not classified here.
    let mut targets = Vec::new();
    for distance in 1..=16 {
        let Some(next) = address.checked_add(distance * 4) else {
            break;
        };
        let Some(word) = text_word(dol, next) else {
            break;
        };
        let rt = (word >> 21) & 31;
        let ra = (word >> 16) & 31;
        let opcode = word >> 26;
        let upper = high << 16;
        let materialized = match opcode {
            14 if ra == register => Some((rt, upper.wrapping_add(word as i16 as i32 as u32))),
            24 if rt == register => Some((ra, upper | u32::from(word as u16))),
            _ => None,
        };
        if let Some((destination, target)) = materialized {
            if dol.text_range(target, 4).is_ok() {
                targets.push(target);
            } else if let Some(methods) = virtual_methods(dol, target)
                && stores_table_pointer(dol, next, destination, TablePlacement::Object)
            {
                targets.extend(methods);
            } else if let Some(callbacks) = copied_callbacks(dol, next, destination, target) {
                targets.extend(callbacks);
            } else if target & 3 == 0
                && let Some(methods) = method_run(dol, target, 0, true)
                && stores_table_pointer(dol, next, destination, TablePlacement::SmallDataGlobal)
            {
                targets.extend(methods);
            }
            if destination == register {
                break;
            }
        } else if !preserves_register(word, register) {
            break;
        }
    }
    targets
}

fn copied_callbacks(
    dol: &Dol<'_>,
    materialized: u32,
    argument: u32,
    table: u32,
) -> Option<Vec<u32>> {
    if !(3..=10).contains(&argument) || table & 3 != 0 {
        return None;
    }
    // The first field must be a callback. Use the copy size to bound the
    // descriptor, allowing optional null callbacks inside that range.
    let first = u32::from_be_bytes(dol.data_range(table, 4).ok()?.try_into().ok()?);
    if first == 0 || first & 3 != 0 || dol.text_range(first, 4).is_err() {
        return None;
    }
    for offset in (4..=48).step_by(4) {
        let pc = materialized.checked_add(offset)?;
        let word = text_word(dol, pc)?;
        if word >> 26 == 18 && word & 1 != 0 {
            let callee = crate::branch_target(pc, word, 0x03ff_fffc, 26);
            let bytes = copied_argument_size(dol, callee, argument)?;
            let mut callbacks = Vec::new();
            for word in dol.data_range(table, bytes).ok()?.chunks_exact(4) {
                let callback = u32::from_be_bytes(word.try_into().ok()?);
                if callback != 0 {
                    if callback & 3 != 0 || dol.text_range(callback, 4).is_err() {
                        return None;
                    }
                    callbacks.push(callback);
                }
            }
            return (callbacks.len() >= 3).then_some(callbacks);
        }
        if !preserves_register(word, argument) {
            break;
        }
    }
    None
}

fn copied_argument_size(dol: &Dol<'_>, entry: u32, argument: u32) -> Option<usize> {
    const MAX_WORDS: usize = 128;
    const NONVOLATILE: u32 = u32::MAX << 14;
    let mut seen = [0; MAX_WORDS];
    let mut pending = vec![(entry, 1u32 << argument)];
    while let Some((pc, mut aliases)) = pending.pop() {
        let Some(offset) = pc.checked_sub(entry) else {
            continue;
        };
        let Some(visited) = seen.get_mut((offset / 4) as usize) else {
            continue;
        };
        aliases &= !*visited;
        if aliases == 0 {
            continue;
        }
        *visited |= aliases;
        let Some(word) = text_word(dol, pc) else {
            continue;
        };
        let rt = (word >> 21) & 31;
        let ra = (word >> 16) & 31;
        let next = pc.wrapping_add(4);
        match word >> 26 {
            16 if word & 1 == 0 => {
                pending.push((crate::branch_target(pc, word, 0xfffc, 16), aliases));
            }
            18 if word & 1 == 0 => {
                pending.push((crate::branch_target(pc, word, 0x03ff_fffc, 26), aliases));
                continue;
            }
            16 | 18 => aliases &= NONVOLATILE,
            19 if matches!((word >> 1) & 1023, 16 | 528) => {
                if word & 1 == 0 {
                    continue;
                }
                aliases &= NONVOLATILE;
            }
            31 if (word >> 1) & 1023 == 444 && (word >> 11) & 31 == rt => {
                let copied = (aliases >> rt) & 1;
                aliases = (aliases & !(1 << ra)) | (copied << ra);
            }
            _ => {
                if word >> 26 == 32
                    && word as u16 == 0
                    && ra != 0
                    && aliases & (1 << ra) != 0
                    && let Some(bytes) = word_copy_size(dol, pc, ra)
                {
                    return Some(bytes);
                }
                for register in 0..32 {
                    if aliases & (1 << register) != 0 && !preserves_register(word, register) {
                        aliases &= !(1 << register);
                    }
                }
            }
        }
        if aliases != 0 {
            pending.push((next, aliases));
        }
    }
    None
}

fn word_copy_size(dol: &Dol<'_>, start: u32, source: u32) -> Option<usize> {
    // An inline fixed-size copy can interleave several loads before their
    // stores. Follow those temporaries and require a single contiguous range
    // at both ends, even when the destination field has a different offset.
    const MAX_WORDS: u16 = 32;
    let mut loaded = [None; 32];
    let mut next_load = 0u16;
    let mut next_store = 0u16;
    let mut destination = None;
    for offset in (0..u32::from(MAX_WORDS) * 12).step_by(4) {
        let word = text_word(dol, start.checked_add(offset)?)?;
        let rt = ((word >> 21) & 31) as usize;
        let ra = (word >> 16) & 31;
        let displacement = word as u16;
        match word >> 26 {
            32 if ra == source => {
                if displacement != next_load
                    || next_load >= 4 * MAX_WORDS
                    || rt as u32 == source
                    || destination.is_some_and(|(base, _)| rt as u32 == base)
                    || loaded[rt].is_some()
                {
                    return None;
                }
                loaded[rt] = Some(next_load);
                next_load += 4;
            }
            36 if loaded[rt].is_some() => {
                if ra == 0 || ra == source || loaded[ra as usize].is_some() {
                    return None;
                }
                let (base, first) = *destination.get_or_insert((ra, displacement));
                if ra != base
                    || usize::from(first) + usize::from(next_store) != usize::from(displacement)
                    || loaded[rt].take() != Some(next_store)
                {
                    return None;
                }
                next_store += 4;
            }
            14 if ra == 0
                && rt as u32 != source
                && destination.is_none_or(|(base, _)| rt as u32 != base)
                && loaded[rt].is_none() => {}
            // Some registrars interleave reads and comparisons for logging
            // with the copy. A pending word must survive until its store.
            32 | 34 | 40 | 42
                if next_load != next_store
                    && ra != source
                    && rt as u32 != source
                    && destination.is_none_or(|(base, _)| rt as u32 != base)
                    && loaded[rt].is_none() => {}
            10 | 11 if next_load != next_store => {}
            24 if word == 0x6000_0000 => {} // nop
            _ => return (next_store >= 12 && next_store == next_load).then_some(next_store.into()),
        }
    }
    None
}

fn preserves_register(word: u32, register: u32) -> bool {
    let rt = (word >> 21) & 31;
    let ra = (word >> 16) & 31;
    match word >> 26 {
        7 | 8 | 12..=15 | 32 | 34 | 40 | 42 => rt != register,
        19 => matches!(
            (word >> 1) & 0x3ff,
            0 | 33 | 129 | 193 | 225 | 257 | 289 | 417 | 449
        ),
        20 | 21 | 23..=29 => ra != register,
        31 => match (word >> 1) & 0x3ff {
            0 | 32 | 467 => true,                                   // cmp, cmpl, mtspr
            11 | 40 | 75 | 266 | 339 | 552 | 778 => rt != register, // Integer and SPR reads
            444 => ra != register,                                  // or, including mr
            _ => false,
        },
        10 | 11 | 36 | 38 | 44 | 47 | 48 | 50 | 52 | 54 => true,
        37 => ra != register, // stwu, including the stack-frame prologue
        _ => false,
    }
}

enum TablePlacement {
    Object,
    SmallDataGlobal,
}

fn stores_table_pointer(
    dol: &Dol<'_>,
    materialized: u32,
    register: u32,
    placement: TablePlacement,
) -> bool {
    // EABI nonvolatile registers often hold a shared table at a loop's entry.
    // Follow their value across local branches and returning calls.
    const WINDOW: usize = 256;
    let mut visited = [false; WINDOW];
    let mut pending = vec![materialized.wrapping_add(4)];
    while let Some(pc) = pending.pop() {
        let Some(offset) = pc.checked_sub(materialized) else {
            continue;
        };
        let index = (offset / 4) as usize;
        if index == 0 || index >= WINDOW || std::mem::replace(&mut visited[index], true) {
            continue;
        }
        let Some(word) = text_word(dol, pc) else {
            continue;
        };
        let rt = (word >> 21) & 31;
        let ra = (word >> 16) & 31;
        let matches_store = match placement {
            TablePlacement::Object => ra != 0 && ra != register && word as u16 == 0,
            // r13 is the EABI writable small-data anchor. Require a
            // null-terminated callback table when a global receives it.
            TablePlacement::SmallDataGlobal => ra == 13 && ra != register,
        };
        if word >> 26 == 36 && rt == register && matches_store {
            return true;
        }
        let next = pc.wrapping_add(4);
        match word >> 26 {
            16 if word & 1 == 0 => {
                pending.push(next);
                pending.push(crate::branch_target(pc, word, 0xfffc, 16));
            }
            18 if word & 1 == 0 => {
                pending.push(crate::branch_target(pc, word, 0x03ff_fffc, 26));
            }
            16 | 18 if register >= 14 => pending.push(next),
            19 if register >= 14 && word & 1 != 0 && matches!((word >> 1) & 1023, 16 | 528) => {
                pending.push(next);
            }
            _ if preserves_register(word, register) => pending.push(next),
            _ => {}
        }
    }
    false
}

fn virtual_methods(dol: &Dol<'_>, address: u32) -> Option<Vec<u32>> {
    // Look for a zero offset-to-top and null RTTI, then a bounded run of
    // aligned text pointers. Some linkers lay out initialized globals
    // immediately after the table, so the next word may be nonzero data.
    if address & 3 != 0 || dol.data_range(address, 8).ok()? != [0; 8] {
        return None;
    }
    method_run(dol, address, 8, false)
}

fn method_run(dol: &Dol<'_>, address: u32, prefix: usize, require_null: bool) -> Option<Vec<u32>> {
    let mut methods = Vec::new();
    for index in 0..=128 {
        let offset = prefix + 4 * index;
        let entry = dol.data_range(address, offset + 4).ok()?;
        let pointer = u32::from_be_bytes(entry[offset..].try_into().ok()?);
        if pointer == 0 || pointer & 3 != 0 || dol.text_range(pointer, 4).is_err() {
            return if require_null {
                (pointer == 0 && methods.len() >= 3).then_some(methods)
            } else {
                (methods.len() >= 2).then_some(methods)
            };
        }
        methods.push(pointer);
    }
    None
}

fn text_word(dol: &Dol<'_>, address: u32) -> Option<u32> {
    let bytes = dol.text_range(address, 4).ok()?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: u32 = 0x8000_4000;
    const TABLE: u32 = 0x8023_1000;
    const RETURN: u32 = 0x4e80_0020;

    fn fixture(store: u32, first_method: u32) -> Vec<u8> {
        let instructions = [0x3c60_8023, 0x3803_1000, store, RETURN, RETURN, RETURN];
        let methods = [0, 0, first_method, TEXT + 20, 0];
        let mut dol = vec![0; 0x100];
        for (offset, value) in [
            (0x00, 0x100),
            (0x1c, 0x118),
            (0x48, TEXT),
            (0x64, TABLE),
            (0x90, 24),
            (0xac, 20),
            (0xe0, TEXT),
        ] {
            dol[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        dol.extend(
            instructions
                .into_iter()
                .chain(methods)
                .flat_map(u32::to_be_bytes),
        );
        dol
    }

    #[test]
    fn discovers_headerless_methods_relative_to_startup_small_data() {
        let words: [u32; 11] = [
            0x4800_0011, // bl register setup
            0x38c2_f000, // addi r6,r2,-4096
            0x90c3_0000, // stw r6,0(r3)
            0x4800_0000, // b self (method code is otherwise unreachable)
            0x3c40_8023, // lis r2,0x8023
            0x6042_2000, // ori r2,r2,0x2000
            0x3da0_8030, // lis r13,0x8030
            0x61ad_4000, // ori r13,r13,0x4000
            RETURN,
            RETURN,
            RETURN,
        ];
        let methods = [TEXT + 36, TEXT + 40, 0x4330_0000];
        let mut image = vec![0; 0x100];
        for (offset, value) in [
            (0, 0x100),
            (0x1c, 0x12c),
            (0x48, TEXT),
            (0x64, TABLE),
            (0x90, 44),
            (0xac, 12),
            (0xe0, TEXT),
        ] {
            image[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        image.extend(words.into_iter().chain(methods).flat_map(u32::to_be_bytes));
        let dol = Dol::parse(&image).unwrap();
        let anchors = small_data_anchors(&dol).unwrap();
        assert_eq!(anchors, [TABLE + 0x1000, 0x8030_4000]);
        assert_eq!(
            small_data_targets(&dol, TEXT + 4, words[1], anchors).unwrap(),
            [TEXT + 36, TEXT + 40]
        );
        let generated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(generated.contains("0x80004024 =>"));
        assert!(generated.contains("0x80004028 =>"));
    }

    #[test]
    fn discovers_methods_when_the_table_pointer_is_written_to_an_object() {
        let image = fixture(0x901f_0000, TEXT + 16); // stw r0,0(r31)
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(targets(&dol, TEXT, 0x3c60_8023), [TEXT + 16, TEXT + 20]);
        let generated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(generated.contains("0x80004010 =>"));
        assert!(generated.contains("0x80004014 =>"));

        for (store, first) in [(0x901f_0004, TEXT + 16), (0x901f_0000, TABLE)] {
            let image = fixture(store, first);
            let dol = Dol::parse(&image).unwrap();
            assert!(targets(&dol, TEXT, 0x3c60_8023).is_empty());
        }
    }

    #[test]
    fn discovers_methods_before_nonzero_initialized_data() {
        let mut image = fixture(0x901f_0000, TEXT + 16);
        let last = image.len() - 4;
        image[last..].copy_from_slice(b"NW4R");
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(targets(&dol, TEXT, 0x3c60_8023), [TEXT + 16, TEXT + 20]);
    }

    #[test]
    fn discovers_headerless_callbacks_installed_in_a_small_data_global() {
        let mut image = fixture(0x900d_9a28, TEXT + 16); // stw r0,-26072(r13)
        for (index, entry) in [TEXT + 12, TEXT + 16, TEXT + 20, 0].into_iter().enumerate() {
            let offset = 0x118 + index * 4;
            image[offset..offset + 4].copy_from_slice(&entry.to_be_bytes());
        }
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(
            targets(&dol, TEXT, 0x3c60_8023),
            [TEXT + 12, TEXT + 16, TEXT + 20]
        );

        image[0x124..0x128].copy_from_slice(b"NW4R");
        let dol = Dol::parse(&image).unwrap();
        assert!(targets(&dol, TEXT, 0x3c60_8023).is_empty());
    }

    #[test]
    fn preserves_callback_high_half_across_an_unrelated_subtraction() {
        let mut image = fixture(0, 0);
        for (index, instruction) in [
            0x3ce0_8000u32, // lis r7,0x8000
            0x7ca0_2850,    // subf r5,r0,r5
            0x38e7_4014,    // addi r7,r7,0x4014
        ]
        .into_iter()
        .enumerate()
        {
            let offset = 0x100 + index * 4;
            image[offset..offset + 4].copy_from_slice(&instruction.to_be_bytes());
        }
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(targets(&dol, TEXT, 0x3ce0_8000), [TEXT + 20]);

        image[0x104..0x108].copy_from_slice(&0x7ce0_2850u32.to_be_bytes()); // subf r7,r0,r5
        let dol = Dol::parse(&image).unwrap();
        assert!(targets(&dol, TEXT, 0x3ce0_8000).is_empty());
    }

    #[test]
    fn discovers_small_data_callbacks_passed_to_an_indexed_registrar() {
        let code = [
            0x3882_f000, // addi r4,r2,-4096
            0x4800_0009, // bl to the registration leaf
            RETURN,
            0x3ca0_802e, // lis r5,0x802e
            0x5460_15ba, // rlwinm r0,r3,2,22,29
            0x38a5_8598, // addi r5,r5,-31336
            0x7c85_012e, // stwx r4,r5,r0
            RETURN,
            RETURN,
            RETURN,
        ];
        let callbacks = [TEXT + 32, TEXT + 36];
        let mut image = vec![0; 0x100];
        for (offset, value) in [
            (0, 0x100),
            (0x1c, 0x128),
            (0x48, TEXT),
            (0x64, TABLE),
            (0x90, 40),
            (0xac, 8),
            (0xe0, TEXT),
        ] {
            image[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        image.extend(code.into_iter().chain(callbacks).flat_map(u32::to_be_bytes));
        let anchors = [TABLE + 0x1000, 0x8030_4000];
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(
            small_data_targets(&dol, TEXT, code[0], anchors).unwrap(),
            callbacks
        );

        image[0x118..0x11c].copy_from_slice(&0x7cc5_012eu32.to_be_bytes()); // stwx r6,r5,r0
        let dol = Dol::parse(&image).unwrap();
        assert!(small_data_targets(&dol, TEXT, code[0], anchors).is_none());
    }

    #[test]
    fn discovers_a_sparse_callback_descriptor_copied_by_a_registrar() {
        let code: [u32; 31] = [
            0x3fe0_8023, // lis r31,0x8023
            0x389f_1000, // addi r4,r31,0x1000
            0xb0be_0348, // sth r5,840(r30)
            0x4800_0009, // bl registrar
            RETURN,
            0x9421_ffe0, // registrar: stwu r1,-32(r1)
            0x7c08_02a6, // mflr r0
            0x7c9e_2378, // mr r30,r4
            0x4182_0008, // beq first source check
            0x4800_0055, // bl log
            0x801e_0008, // first source check: lwz r0,8(r30)
            0x4182_0034, // beq return (without copying)
            0x809e_0000, // lwz r4,0(r30)
            0x3860_0001, // li r3,1
            0x801e_0004, // lwz r0,4(r30)
            0x88c5_0020, // lbz r6,32(r5)
            0x9085_0004, // stw r4,4(r5)
            0x2806_0004, // cmplwi r6,4
            0x9005_0008, // stw r0,8(r5)
            0x809e_0008, // lwz r4,8(r30)
            0x801e_000c, // lwz r0,12(r30)
            0x9085_000c, // stw r4,12(r5)
            0x9005_0010, // stw r0,16(r5)
            0x8001_0024, // lwz r0,36(r1)
            RETURN,
            RETURN,
            RETURN,
            RETURN,
            RETURN,
            RETURN,
            RETURN,
        ];
        let callbacks = [TEXT + 104, TEXT + 108, TEXT + 112];
        let data = [callbacks[0], 0, callbacks[1], callbacks[2], TEXT + 116];
        let mut image = vec![0; 0x100];
        for (offset, value) in [
            (0, 0x100),
            (0x1c, 0x100 + 4 * code.len() as u32),
            (0x48, TEXT),
            (0x64, TABLE),
            (0x90, 4 * code.len() as u32),
            (0xac, 4 * data.len() as u32),
            (0xe0, TEXT),
        ] {
            image[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        image.extend(code.into_iter().chain(data).flat_map(u32::to_be_bytes));
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(targets(&dol, TEXT, code[0]), callbacks);
        let generated = crate::translate_dol(&dol, &[]).unwrap();
        for callback in callbacks {
            assert!(generated.contains(&format!("{callback:#010x} =>")));
        }
        assert!(!generated.contains("0x80004074 =>"));

        for (index, replacement) in [
            (2, 0x3880_0000u32),           // Caller clobbers the table argument.
            (7, 0x7c80_2378),              // mr r0,r4 does not establish a stable source.
            (15, 0x8885_0020),             // Side read clobbers a word awaiting a store.
            (21, 0x9086_000c),             // Store into a different destination object.
            (23, 0x809e_0010),             // Partial copy with no final store.
            (code.len() + 1, 0xfedc_ba98), // The copied descriptor has a non-code word.
        ] {
            let mut altered = image.clone();
            let offset = 0x100 + index * 4;
            altered[offset..offset + 4].copy_from_slice(&replacement.to_be_bytes());
            let dol = Dol::parse(&altered).unwrap();
            assert!(targets(&dol, TEXT, code[0]).is_empty(), "case {index}");
        }
    }

    #[test]
    fn follows_nonvolatile_table_pointer_into_a_loop_after_a_call() {
        const WORDS: usize = 32;
        let mut image = fixture(0x901f_0000, TEXT + 16);
        let table = image.split_off(0x118);
        image.truncate(0x100);
        image[0x1c..0x20].copy_from_slice(&(0x100u32 + 4 * WORDS as u32).to_be_bytes());
        image[0x90..0x94].copy_from_slice(&(4 * WORDS as u32).to_be_bytes());
        let mut code = [RETURN; WORDS];
        code[0] = 0x3e60_8023; // lis r19,0x8023
        code[1] = 0x3a73_1000; // addi r19,r19,0x1000
        code[2] = 0x4800_0058; // b .+88 to the loop condition
        code[4] = 0x4800_006d; // bl .+108 to a returning callee
        code[5] = 0x4cc6_3182; // crxor 6,6,6
        code[6] = 0x927f_0000; // stw r19,0(r31)
        code[24] = 0x4082_ffb0; // bne .-80 to the loop body
        image.extend(code.into_iter().flat_map(u32::to_be_bytes));
        image.extend(table);
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(targets(&dol, TEXT, code[0]), [TEXT + 16, TEXT + 20]);

        image[0x10c..0x110].copy_from_slice(&0x7d89_03a6u32.to_be_bytes()); // mtctr r12
        image[0x110..0x114].copy_from_slice(&0x4e80_0421u32.to_be_bytes()); // bctrl
        let dol = Dol::parse(&image).unwrap();
        assert_eq!(targets(&dol, TEXT, code[0]), [TEXT + 16, TEXT + 20]);

        // A call can clobber a volatile register, so the same layout alone
        // cannot prove a table installation through r3.
        image[0x100..0x104].copy_from_slice(&0x3c60_8023u32.to_be_bytes());
        image[0x104..0x108].copy_from_slice(&0x3863_1000u32.to_be_bytes());
        image[0x118..0x11c].copy_from_slice(&0x907f_0000u32.to_be_bytes());
        let dol = Dol::parse(&image).unwrap();
        assert!(targets(&dol, TEXT, 0x3c60_8023).is_empty());
    }
}
