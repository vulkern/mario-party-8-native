//! Absolute target tables emitted for switch dispatch and constructor lists.

use std::collections::BTreeSet;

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
    local_table_targets(dol, branch)
        .or_else(|| hoisted_table_targets(dol, branch))
        .or_else(|| byte_dispatch_targets(dol, branch))
        .or_else(|| state_action_targets(dol, branch))
        .or_else(|| guarded_report_targets(dol, branch))
        .or_else(|| masked_byte_call_targets(dol, branch))
}

fn guarded_report_targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let start = branch.checked_sub(64)?;
    let mut words = dol.text_range(start, 68).ok()?.chunks_exact(4).map(word);
    let [
        read_id,
        lower,
        below,
        upper,
        above,
        disable,
        reload_id,
        high,
        save,
        channel,
        subtract,
        low,
        scale,
        report,
        target,
        counter,
        call,
    ] = std::array::from_fn(|_| words.next().unwrap());
    let input = ra(read_id);
    let saved_input = ra(reload_id);
    let id = rs(read_id);
    let reloaded = rs(reload_id);
    let table_reg = rs(high);
    let index = rs(subtract);
    let function = rs(target);
    let minimum = u32::from(lower as u16);
    let maximum = u32::from(upper as u16);
    let reject = branch_target(start + 8, below, 0xfffc, 16);

    // WPAD guards an unsigned report ID, disables interrupts using a
    // no-memory leaf, then reloads that same ID through a saved pointer.
    // The table index subtracts the guarded lower bound before scaling.
    if read_id != (34 << 26) | (id << 21) | (input << 16)
        || input == 0
        || read_id == reload_id
        || id == saved_input
        || lower >> 16 != (10 << 10) | id
        || upper >> 16 != lower >> 16
        || minimum > maximum
        || maximum > 255
        || below >> 16 != 0x4180
        || above >> 16 != 0x4181
        || (below | above) & 3 != 0
        || reject <= branch
        || reject != branch_target(start + 16, above, 0xfffc, 16)
        || dol.text_range(reject, 4).is_err()
        || disable >> 26 != 18
        || disable & 3 != 1
        || reload_id != (34 << 26) | (reloaded << 21) | (saved_input << 16)
        || saved_input < 14
        || reloaded == 0
        || reloaded == saved_input
        || high >> 26 != 15
        || ra(high) != 0
        || table_reg == 0
        || table_reg == reloaded
        || table_reg == index
        || table_reg == saved_input
        || save != move_register(ra(save), 3)
        || [reloaded, saved_input, table_reg].contains(&ra(save))
        || channel != move_register(3, rs(channel))
        || reloaded == 3
        || table_reg == 3
        || subtract >> 16 != (14 << 10) | (index << 5) | reloaded
        || i32::from(subtract as i16) != -(minimum as i32)
        || index == saved_input
        || low >> 16 != (14 << 10) | (table_reg << 5) | table_reg
        || scale != 0x5400_103a | (index << 21) | (index << 16)
        || report != move_register(4, saved_input)
        || index == 4
        || table_reg == 4
        || target != (31 << 26) | (function << 21) | (table_reg << 16) | (index << 11) | (23 << 1)
        || counter != 0x7c09_03a6 | (function << 21)
        || call != 0x4e80_0421
    {
        return None;
    }
    let (saved_at, copy) = prior_write(dol, start, saved_input, None)?;
    if copy != move_register(saved_input, input)
        || !(saved_at + 4..start).step_by(4).all(|pc| {
            instruction(dol, pc).is_some_and(|value| {
                loop_writes(value).is_some_and(|written| written & (1 << input) == 0)
            })
        })
    {
        return None;
    }
    let disable_pc = branch_target(start + 20, disable, 0x03ff_fffc, 26);
    let leaf = dol.text_range(disable_pc, 20).ok()?;
    if !leaf.chunks_exact(4).map(word).eq([
        0x7c60_00a6, // mfmsr r3
        0x5464_045e, // clear EE in r4
        0x7c80_0124, // mtmsr r4
        0x5463_8ffe, // return previous EE
        0x4e80_0020, // blr
    ]) {
        return None;
    }

    let table = (high << 16).wrapping_add_signed(i32::from(low as i16));
    absolute_entries(dol, table, (maximum - minimum + 1) as usize)
}

fn move_register(destination: u32, source: u32) -> u32 {
    (31 << 26) | (source << 21) | (destination << 16) | (source << 11) | (444 << 1)
}

fn state_action_targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let start = branch.checked_sub(84)?;
    let mut words = dol.text_range(start, 88).ok()?.chunks_exact(4).map(word);
    let [
        state,
        rows_high,
        rows_low,
        event_byte,
        state_index,
        row_offset,
        event_offset,
        row,
        pair,
        next_state,
        store,
        action,
        compare,
        guard,
        actions_high,
        scale,
        actions_low,
        object_arg,
        target,
        data_arg,
        counter,
        call,
    ] = std::array::from_fn(|_| words.next().unwrap());
    let rows = rs(rows_high);
    let actions = rs(actions_high);
    let entries = usize::from(compare as u16);
    let object = ra(state);
    let event = ra(event_byte);
    let row_reg = rs(row);
    let event_index = ra(event_offset);
    let pair_reg = rs(pair);
    let target_reg = rs(target);
    // Each two-byte state row entry stores an action index and the next state.
    // The guest checks the sentinel before indexing the separate callback array.
    if state >> 26 != 34
        || rows_high >> 26 != 15
        || ra(rows_high) != 0
        || rows == 0
        || rows == rs(state)
        || rows == event
        || rows == rs(event_byte)
        || rows_low >> 16 != (14 << 10) | (rows << 5) | rows
        || event_byte >> 26 != 21
        || event_byte & 0x7ff != 0x63e
        || state_index != (14 << 26) | (rs(state) << 16) | 0xffff
        || rs(state) == 0
        || rs(state) == rs(event_byte)
        || rs(event_byte) == 0
        || row_offset != 0x5400_103a
        || event_offset >> 26 != 21
        || event_offset & 0x7ff != 0x03c
        || rb(event_offset) != 1
        || rs(event_offset) != event
        || event_index == 0
        || event_index == rows
        || row_reg == 0
        || row_reg == event_index
        || row != (31 << 26) | (row_reg << 21) | (rows << 16) | (23 << 1)
        || pair
            != (31 << 26) | (pair_reg << 21) | (row_reg << 16) | (event_index << 11) | (266 << 1)
        || pair_reg == 0
        || pair_reg == object
        || pair_reg == row_reg
        || pair_reg == event_index
        || next_state != 0x8800_0001 | (pair_reg << 16)
        || store != (38 << 26) | (object << 16) | u32::from(state as u16)
        || object == 0
        || object == rs(state)
        || object == rows
        || object == event
        || object == row_reg
        || object == event_index
        || action != (31 << 26) | (row_reg << 16) | (event_index << 11) | (87 << 1)
        || compare != 0x2800_0000 | entries as u32
        || !(1..=255).contains(&entries)
        || guard != 0x4182_0024
        || actions_high >> 26 != 15
        || ra(actions_high) != 0
        || actions == 0
        || actions == object
        || scale != 0x5400_15ba
        || actions_low >> 16 != (14 << 10) | (actions << 5) | actions
        || object_arg != (31 << 26) | (object << 21) | (3 << 16) | (object << 11) | (444 << 1)
        || actions == 3
        || target != (31 << 26) | (target_reg << 21) | (actions << 16) | (23 << 1)
        || data_arg >> 26 != 31
        || data_arg & 0x7ff != 444 << 1
        || rs(data_arg) != rb(data_arg)
        || ra(data_arg) == target_reg
        || counter != 0x7c09_03a6 | (target_reg << 21)
        || call != 0x4e80_0421
    {
        return None;
    }

    let row_pointers = (rows_high << 16).wrapping_add_signed(i32::from(rows_low as i16));
    let table = (actions_high << 16).wrapping_add_signed(i32::from(actions_low as i16));
    let rows_start = table.checked_add(entries as u32 * 4)?;
    if row_pointers & 3 != 0 {
        return None;
    }
    let first_pointers = dol.data_range(row_pointers, 8).ok()?;
    let row_len = word(&first_pointers[4..]).checked_sub(rows_start)?;
    let bytes = row_pointers.checked_sub(rows_start)?;
    if word(&first_pointers[..4]) != rows_start
        || row_len == 0
        || row_len > 512
        || row_len % 2 != 0
        || bytes % row_len != 0
    {
        return None;
    }
    let state_count = bytes / row_len;
    if !(2..=255).contains(&state_count) {
        return None;
    }
    let pointers = dol
        .data_range(row_pointers, state_count as usize * 4)
        .ok()?;
    let state_rows = dol.data_range(rows_start, bytes as usize).ok()?;
    if pointers
        .chunks_exact(4)
        .enumerate()
        .any(|(index, pointer)| word(pointer) != rows_start + index as u32 * row_len)
        || state_rows.chunks_exact(2).any(|pair| {
            usize::from(pair[0]) > entries || !(1..=state_count).contains(&u32::from(pair[1]))
        })
    {
        return None;
    }
    absolute_entries(dol, table, entries)
}

fn masked_byte_call_targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let start = branch.checked_sub(28)?;
    let mut words = dol.text_range(start, 32).ok()?.chunks_exact(4).map(word);
    let [byte_load, mask, scale, high, low, load, counter, call] =
        std::array::from_fn(|_| words.next().unwrap());
    let selector = rs(byte_load);
    let masked = ra(mask);
    let index = ra(scale);
    let table_register = rs(high);
    let mask_begin = (mask >> 6) & 31;
    // lbz, clrlwi and slwi produce a bounded byte index. The base must
    // still be the known lis/addi address when lwzx reads the callback.
    if byte_load >> 26 != 34
        || mask >> 26 != 21
        || rb(mask) != 0
        || (mask >> 1) & 31 != 31
        || mask & 1 != 0
        || !(24..=31).contains(&mask_begin)
        || rs(mask) != selector
        || scale >> 26 != 21
        || scale & 0x7ff != 0x03a
        || rb(scale) != 2
        || rs(scale) != masked
        || high >> 26 != 15
        || ra(high) != 0
        || table_register == 0
        || table_register == index
        || low >> 26 != 14
        || rs(low) != table_register
        || ra(low) != table_register
        || load >> 26 != 31
        || load & 0x7ff != 23 << 1
        || ra(load) != table_register
        || rb(load) != index
        || counter & 0xfc1f_ffff != 0x7c09_03a6
        || rs(counter) != rs(load)
        || call != 0x4e80_0421
    {
        return None;
    }

    // Only the initialized function pointers at this address are roots.
    // A byte mask can allow more values than the guest object ever stores.
    let table = (high << 16).wrapping_add(low as i16 as i32 as u32);
    if table & 3 != 0 {
        return None;
    }
    let mut targets = Vec::new();
    for offset in (0..4 * (1 << (32 - mask_begin))).step_by(4) {
        let Some(bytes) = dol.data_range(table, offset + 4).ok() else {
            break;
        };
        let pc = word(&bytes[offset..]);
        if pc & 3 != 0 || dol.text_range(pc, 4).is_err() {
            break;
        }
        targets.push(pc);
    }
    (targets.len() >= 2).then_some(targets)
}

fn byte_dispatch_targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let start = branch.checked_sub(28)?;
    let mut words = dol.text_range(start, 32).ok()?.chunks_exact(4).map(word);
    let [
        byte_load,
        compare,
        guard,
        scale,
        argument,
        load,
        counter,
        call,
    ] = std::array::from_fn(|_| words.next().unwrap());
    let selector = rs(byte_load);
    let table_register = ra(load);
    let index = ra(scale);
    let guard_pc = start + 8;
    let entries = usize::from(compare as u16);
    // This dispatcher reads a byte selector, skips the sentinel and calls an
    // absolute function pointer. The byte table follows the function table.
    if byte_load >> 26 != 31
        || byte_load & 0x7ff != 87 << 1
        || compare >> 26 != 10
        || compare & 0x0060_0000 != 0
        || ra(compare) != selector
        || !(1..=255).contains(&entries)
        || guard >> 26 != 16
        || rs(guard) != 12
        || ra(guard) != 4 * ((compare >> 23) & 7) + 2
        || guard & 3 != 0
        || (start..=branch).contains(&branch_target(guard_pc, guard, 0xfffc, 16))
        || scale >> 26 != 21
        || scale & 0x7ff != 0x5ba
        || rb(scale) != 2
        || rs(scale) != selector
        || argument >> 26 != 31
        || argument & 0x7ff != 444 << 1
        || rs(argument) != rb(argument)
        || ra(argument) == table_register
        || ra(argument) == index
        || load >> 26 != 31
        || load & 0x7ff != 23 << 1
        || table_register == 0
        || table_register == index
        || rb(load) != index
        || counter & 0xfc1f_ffff != 0x7c09_03a6
        || rs(counter) != rs(load)
        || call != 0x4e80_0421
    {
        return None;
    }

    let table = materialized_address(dol, start + 20, table_register, Some(guard_pc))?;
    let byte_table = table.checked_add((entries * 4) as u32)?;
    let has_lookup_base = [ra(byte_load), rb(byte_load)].into_iter().any(|register| {
        let Some((pc, add)) = prior_write(dol, start, register, None) else {
            return false;
        };
        add >> 26 == 31
            && add & 0x7ff == 266 << 1
            && [ra(add), rb(add)]
                .into_iter()
                .any(|base| materialized_address(dol, pc, base, None) == Some(byte_table))
    });
    if !has_lookup_base
        || !dol
            .data_range(byte_table, 1)
            .ok()?
            .iter()
            .all(|&index| usize::from(index) <= entries)
    {
        return None;
    }
    absolute_entries(dol, table, entries)
}

fn materialized_address(dol: &Dol<'_>, at: u32, reg: u32, guard: Option<u32>) -> Option<u32> {
    let (pc, low) = prior_write(dol, at, reg, guard)?;
    if low >> 26 != 14 || ra(low) != reg {
        return None;
    }
    let (_, high) = prior_write(dol, pc, reg, guard)?;
    (high >> 26 == 15 && ra(high) == 0)
        .then_some((high << 16).wrapping_add(low as i16 as i32 as u32))
}

fn prior_write(dol: &Dol<'_>, at: u32, reg: u32, guard: Option<u32>) -> Option<(u32, u32)> {
    for distance in 1..=32 {
        let pc = at.checked_sub(distance * 4)?;
        if guard == Some(pc) {
            continue;
        }
        let instruction = instruction(dol, pc)?;
        if loop_writes(instruction)? & (1 << reg) != 0 {
            return Some((pc, instruction));
        }
    }
    None
}

fn local_table_targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let guard_address = branch.checked_sub(6 * 4)?;
    let mut words = dol
        .text_range(guard_address, 7 * 4)
        .ok()?
        .chunks_exact(4)
        .map(word);
    let [mut guard, mut high, mut scale, mut low, load, counter, jump] =
        std::array::from_fn(|_| words.next().unwrap());

    // cmplwi index, max; bgt default or bgtlr. Only the fall-through uses the table.
    let scale_before_compare = high >> 26 == 16 || is_unlinked_lr_branch(high);
    let guard_address = if scale_before_compare {
        guard = high;
        high = scale;
        guard_address + 4
    } else {
        guard_address
    };
    let (compare_address, compare, guard_writes) = switch_compare(dol, guard_address)?;
    if jump & !1 != 0x4e80_0420 {
        return None;
    }
    let default = if is_unlinked_lr_branch(guard) && switch_guard_condition(compare, guard) {
        None
    } else {
        Some(switch_default(guard_address, compare, guard)?)
    };
    // Some schedules put the independent index scaling before the table base
    // or before the comparison. Verify that neither the comparison nor the
    // load observes an index clobbered by instructions in between.
    let mut start = compare_address;
    let scale_first = high >> 26 == 21;
    if scale_before_compare {
        let index = ra(compare);
        let scaled_index = if ra(load) == rs(high) {
            rb(load)
        } else {
            ra(load)
        };
        if index == scaled_index || guard_writes & (1 << scaled_index) != 0 {
            return None;
        }
        (start, scale) = earlier_scale(dol, compare_address, index, scaled_index)?;
    } else if scale_first {
        std::mem::swap(&mut high, &mut scale);
    } else if low >> 26 == 21 {
        std::mem::swap(&mut low, &mut scale);
    }
    if default.is_some_and(|target| (start..=branch).contains(&target))
        || high >> 26 != 15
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
        || (ra(compare) == rs(high) && !scale_first && !scale_before_compare)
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

    table_entries(dol, high, low, compare)
}

fn switch_default(address: u32, compare: u32, guard: u32) -> Option<u32> {
    (guard >> 26 == 16 && guard & 3 == 0 && switch_guard_condition(compare, guard))
        .then(|| branch_target(address, guard, 0xfffc, 16))
}

fn is_unlinked_lr_branch(word: u32) -> bool {
    word & 0xfc00_ffff == 0x4c00_0020
}

fn switch_guard_condition(compare: u32, guard: u32) -> bool {
    let field = (compare >> 23) & 7;
    compare & 0x0060_0000 == 0 && rs(guard) == 12 && ra(guard) == 4 * field + 1
}

fn table_entries(dol: &Dol<'_>, high: u32, low: u32, compare: u32) -> Option<Vec<u32>> {
    let table = (high << 16).wrapping_add(low as i16 as i32 as u32);
    absolute_entries(dol, table, usize::from(compare as u16) + 1)
}

fn absolute_entries(dol: &Dol<'_>, table: u32, entries: usize) -> Option<Vec<u32>> {
    if table & 3 != 0 {
        return None;
    }
    let bytes = dol.data_range(table, entries * 4).ok()?;
    bytes
        .chunks_exact(4)
        .map(|bytes| {
            let target = word(bytes);
            if target & 3 != 0 {
                return None;
            }
            dol.text_range(target, 4).ok()?;
            Some(target)
        })
        .collect()
}

fn hoisted_table_targets(dol: &Dol<'_>, branch: u32) -> Option<Vec<u32>> {
    let guard_address = branch.checked_sub(5 * 4)?;
    let mut words = dol
        .text_range(guard_address, 6 * 4)
        .ok()?
        .chunks_exact(4)
        .map(word);
    let [guard, low, scale, load, counter, jump] = std::array::from_fn(|_| words.next().unwrap());
    let (compare_address, compare, guard_writes) = switch_compare(dol, guard_address)?;
    let default = switch_default(guard_address, compare, guard)?;
    let base = ra(low);
    let temporary = rs(low);
    if jump != 0x4e80_0420
        || low >> 26 != 14
        || base == 0
        || base == temporary
        || guard_writes & (1 << base) != 0
        || temporary == ra(compare)
        || scale >> 26 != 21
        || scale & 0x7ff != 0x03a
        || rb(scale) != 2
        || rs(scale) != ra(compare)
        || ra(scale) == temporary
        || load >> 26 != 31
        || load & 0x7ff != 23 << 1
        || ra(load) != temporary
        || rb(load) != ra(scale)
        || ra(load) == 0
        || counter & 0xfc1f_ffff != 0x7c09_03a6
        || rs(counter) != rs(load)
    {
        return None;
    }

    // The upper half can be scheduled in the same block before the guard,
    // even when addi writes the completed pointer to a different register.
    if let Some((start, high)) = earlier_table_base(dol, compare_address, base) {
        if (start..=branch).contains(&default) {
            return None;
        }
        return table_entries(dol, high, low, compare);
    }

    if let Some(targets) = forward_switch_targets(dol, branch, default, low, compare) {
        return Some(targets);
    }

    // The preheader jumps forward to the loop test. The test's backedge enters
    // the guarded body, which must preserve the high-half register throughout.
    let entry = earlier_loop_entry(dol, compare_address, branch, base)?;
    let body = entry + 4;
    let header = branch_target(entry, instruction(dol, entry)?, 0x03ff_fffc, 26);
    let backedge = (header..header.checked_add(SWITCH_LOOKBACK * 4)?)
        .step_by(4)
        .find(|&pc| {
            instruction(dol, pc).is_some_and(|value| {
                value >> 26 == 16 && value & 3 == 0 && branch_target(pc, value, 0xfffc, 16) == body
            })
        })?;
    let (_, high) = earlier_table_base(dol, entry, base)?;
    let valid_case = |target| (branch + 4..=header).contains(&target);
    let targets = table_entries(dol, high, low, compare)?;
    if !valid_case(default) || !targets.iter().copied().all(valid_case) {
        return None;
    }
    for pc in (body..=backedge).step_by(4) {
        let value = instruction(dol, pc)?;
        let direct_target = match value >> 26 {
            16 if value & 3 == 0 => Some(branch_target(pc, value, 0xfffc, 16)),
            18 if value & 3 == 0 => Some(branch_target(pc, value, 0x03ff_fffc, 26)),
            19 if pc == branch => None,
            _ if loop_writes(value)? & (1 << base) == 0 => None,
            _ => return None,
        };
        if direct_target.is_some_and(|target| !(body..=backedge).contains(&target)) {
            return None;
        }
    }
    Some(targets)
}

fn forward_switch_targets(
    dol: &Dol<'_>,
    branch: u32,
    default: u32,
    low: u32,
    compare: u32,
) -> Option<Vec<u32>> {
    let base = ra(low);
    let highest = branch.checked_add(0x1000)?;
    if base < 14 || !(branch + 4..=highest).contains(&default) {
        return None;
    }

    // In several SDK loops the packet bounds checks jump around the first
    // switch, and a case can lead back to the loop header before the switch.
    // Find the function's frame setup and track the table base through these
    // edges and through the cases that can loop back.
    let entry = switch_function_entry(dol, branch)?;
    let (initialized, high) = (entry..branch).step_by(4).find_map(|pc| {
        let value = instruction(dol, pc)?;
        (value >> 26 == 15 && ra(value) == 0 && rs(value) == base).then_some((pc, value))
    })?;
    let targets = table_entries(dol, high, low, compare)?;
    let range = entry..=highest;
    if !targets
        .iter()
        .all(|&pc| range.contains(&pc) && pc > initialized)
    {
        return None;
    }

    let mut pending = vec![(entry, false)];
    let mut seen = BTreeSet::new();
    let mut reached = false;
    while let Some((pc, known)) = pending.pop() {
        if !range.contains(&pc) || !seen.insert((pc, known)) {
            continue;
        }
        if pc == branch {
            if !known {
                return None;
            }
            reached = true;
            pending.extend(targets.iter().map(|&target| (target, known)));
            continue;
        }
        let value = instruction(dol, pc)?;
        let next = pc + 4;
        match value >> 26 {
            16 if value & 1 == 0 => {
                pending.push((branch_target(pc, value, 0xfffc, 16), known));
                pending.push((next, known));
            }
            18 if value & 1 == 0 => {
                pending.push((branch_target(pc, value, 0x03ff_fffc, 26), known));
            }
            // Calls preserve the nonvolatile table register.
            16 | 18 => pending.push((next, known)),
            19 if matches!((value >> 1) & 0x3ff, 16 | 528) => {
                if value & 1 != 0 || rs(value) & 20 != 20 {
                    pending.push((next, known));
                }
            }
            _ if value == 0x4c00_0064 => {}
            _ => pending.push((
                next,
                pc == initialized || known && preserves_base(value, base),
            )),
        }
    }
    reached.then_some(targets)
}

fn switch_function_entry(dol: &Dol<'_>, branch: u32) -> Option<u32> {
    for distance in 1..=64 {
        let pc = branch.checked_sub(distance * 4)?;
        let value = instruction(dol, pc)?;
        if value >> 16 == 0x9421 && (value as i16) < 0 {
            return Some(pc);
        }
        if matches!(value, 0x4e80_0020 | 0x4c00_0064) {
            return None;
        }
    }
    None
}

fn preserves_base(value: u32, base: u32) -> bool {
    let written = match value >> 26 {
        7 | 8 | 12 | 13 | 14 | 15 | 32 | 34 | 40 | 42 => 1 << rs(value),
        33 | 35 | 41 | 43 => (1 << rs(value)) | (1 << ra(value)),
        37 | 39 | 45 | 49 | 51 | 53 | 55 => 1 << ra(value),
        46 => u32::MAX << rs(value),
        3 | 10 | 11 | 19 | 36 | 38 | 44 | 47 | 48 | 50 | 52 | 54 | 59 | 63 => 0,
        20 | 21 | 23..=29 => 1 << ra(value),
        31 => match (value >> 1) & 0x3ff {
            0 | 32 | 144 | 150 | 151 | 215 | 407 | 467 => 0,
            26 | 28 | 60 | 124 | 284 | 316 | 412 | 444 | 476 | 536 | 792 | 824 | 922 | 954 => {
                1 << ra(value)
            }
            19 | 23 | 40 | 87 | 104 | 235 | 266 | 279 | 339 | 343 | 371 | 459 | 491 => {
                1 << rs(value)
            }
            _ => return false,
        },
        _ => return false,
    };
    written & (1 << base) == 0
}

fn earlier_loop_entry(dol: &Dol<'_>, compare: u32, branch: u32, base: u32) -> Option<u32> {
    for distance in 1..=SWITCH_LOOKBACK {
        let pc = compare.checked_sub(distance * 4)?;
        let value = instruction(dol, pc)?;
        if value >> 26 == 18 && value & 3 == 0 {
            let header = branch_target(pc, value, 0x03ff_fffc, 26);
            return (branch + 4..=branch.checked_add(0x1000)?)
                .contains(&header)
                .then_some(pc);
        }
        if loop_writes(value)? & (1 << base) != 0 {
            return None;
        }
    }
    None
}

fn earlier_table_base(dol: &Dol<'_>, entry: u32, base: u32) -> Option<(u32, u32)> {
    for distance in 1..=SWITCH_LOOKBACK {
        let pc = entry.checked_sub(distance * 4)?;
        let value = instruction(dol, pc)?;
        if value >> 26 == 15 && ra(value) == 0 && rs(value) == base {
            return Some((pc, value));
        }
        if loop_writes(value)? & (1 << base) != 0 {
            return None;
        }
    }
    None
}

fn loop_writes(value: u32) -> Option<u32> {
    match value >> 26 {
        10 | 11 => Some(0),                                  // cmplwi, cmpwi
        20 | 21 | 24 | 25 => Some(1 << ra(value)),           // rotate/mask, ori, oris
        34 | 40 | 42 => Some(1 << rs(value)),                // lbz, lhz, lha
        31 if value & 0xfc1f_ffff == 0x7c09_03a6 => Some(0), // mtctr
        31 if matches!(value & 0x7ff, 46 | 80 | 174 | 1104) => Some(1 << rs(value)), // lwzx, subf, lbzx, subfo
        _ => scheduling_writes(value),
    }
}

fn instruction(dol: &Dol<'_>, pc: u32) -> Option<u32> {
    Some(word(dol.text_range(pc, 4).ok()?))
}

const SWITCH_LOOKBACK: u32 = 12;

fn switch_compare(dol: &Dol<'_>, guard: u32) -> Option<(u32, u32, u32)> {
    let mut assigned = 0u32;
    for distance in 1..=SWITCH_LOOKBACK {
        let address = guard.checked_sub(distance * 4)?;
        let instruction = word(dol.text_range(address, 4).ok()?);
        if instruction >> 26 == 10 {
            return (assigned & (1 << ra(instruction)) == 0).then_some((
                address,
                instruction,
                assigned,
            ));
        }
        assigned |= scheduling_writes(instruction)?;
    }
    None
}

fn earlier_scale(dol: &Dol<'_>, compare: u32, index: u32, scaled: u32) -> Option<(u32, u32)> {
    for distance in 1..=SWITCH_LOOKBACK {
        let address = compare.checked_sub(distance * 4)?;
        let instruction = word(dol.text_range(address, 4).ok()?);
        if instruction >> 26 == 21 && ra(instruction) == scaled {
            return (rs(instruction) == index).then_some((address, instruction));
        }
        if scheduling_writes(instruction)? & ((1 << index) | (1 << scaled)) != 0 {
            return None;
        }
    }
    None
}

// Straight-line instructions used for scheduling around a switch. Reject
// all instructions that might change the condition register or branch.
fn scheduling_writes(instruction: u32) -> Option<u32> {
    match instruction >> 26 {
        14 | 15 | 32 => Some(1 << rs(instruction)), // addi, addis, lwz
        36 | 38 | 44 => Some(0),                    // stw, stb, sth
        20 | 21 if instruction & 1 == 0 => Some(1 << ra(instruction)), // rlwimi, rlwinm
        31 if instruction & 1 == 0 => match (instruction >> 1) & 0x3ff {
            24 | 444 => Some(1 << ra(instruction)),  // slw, or
            266 | 778 => Some(1 << rs(instruction)), // add, addo
            _ => None,
        },
        _ => None,
    }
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
    fn discovers_switch_with_conditional_return_for_out_of_range_selectors() {
        let entries = [TEXT + 32, TEXT + 36];
        let mut words = WORDS;
        words[1] = 0x4d81_0020; // bgtlr
        let bytes = image(&words, &entries);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 28), Some(entries.to_vec()));
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x80004020 =>"));
        assert!(translated.contains("0x80004024 =>"));

        for guard in [0x4d82_0020, 0x4d85_0020, 0x4d81_0021] {
            words[1] = guard; // wrong CR bit or field, or writes LR
            let bytes = image(&words, &entries);
            assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 28).is_none());
        }
    }

    #[test]
    fn discovers_the_cases_of_a_loop_with_a_backward_table_target() {
        let words = [
            0x9421_fff0, // stwu r1,-16(r1)
            0x3f40_8002, // lis r26,0x8002
            0x2c04_0000, // cmpwi r4,0
            0x4182_0028, // beq exit
            0x2807_0001, // cmplwi r7,1
            0x4181_0020, // bgt exit
            0x387a_8040, // addi r3,r26,-32704
            0x54e0_103a, // slwi r0,r7,2
            0x7c63_002e, // lwzx r3,r3,r0
            0x7c69_03a6, // mtctr r3
            0x4e80_0420, // bctr
            0x6000_0000, // case preserves r26
            0x4bff_ffd8, // case jumps to the loop head
            0x4e80_0020, // exit
        ];
        let entries = [TEXT + 44, TEXT + 8];
        let bytes = image(&words, &entries);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 40), Some(entries.to_vec()));
        assert!(
            crate::translate_dol(&dol, &[])
                .unwrap()
                .contains("0x8000402c =>")
        );

        let mut changed = words;
        changed[11] = 0x3b40_0000; // li r26,0 before returning to the switch
        let bytes = image(&changed, &entries);
        assert_eq!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 40), None);
    }

    #[test]
    fn discovers_calls_selected_through_an_adjacent_byte_table() {
        let words = [
            0x3fe0_8002, // lis r31,0x8002
            0x3bff_8040, // addi r31,r31,-32704
            0x3fc0_8002, // lis r30,0x8002
            0x3bde_8048, // addi r30,r30,-32696
            0x7c1d_f214, // add r0,r29,r30
            0x7c03_00ae, // lbzx r0,r3,r0
            0x2800_0002, // cmplwi r0,2
            0x4182_0018, // beq sentinel case
            0x5400_15ba, // rlwinm r0,r0,2,22,29
            0x7f83_e378, // mr r3,r28
            0x7d9f_002e, // lwzx r12,r31,r0
            0x7d89_03a6, // mtctr r12
            0x4e80_0421, // bctrl
            0x4e80_0020, // sentinel / return
            0x4e80_0020, // first callback
            0x4e80_0020, // second callback
        ];
        let branch = TEXT + 48;
        let entries = [TEXT + 56, TEXT + 60];
        let bytes = image(&words, &[entries[0], entries[1], 0x0001_0202]);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, branch), Some(entries.to_vec()));
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x80004038 =>"));
        assert!(translated.contains("0x8000403c =>"));

        let mut clobbered = words;
        clobbered[9] = 0x7f9f_e378; // mr r31,r28 discards the proven pointer table
        let bytes = image(&clobbered, &[entries[0], entries[1], 0x0001_0202]);
        assert_eq!(targets(&Dol::parse(&bytes).unwrap(), branch), None);
        let bytes = image(&words, &[entries[0], entries[1], 0x0301_0202]);
        assert_eq!(targets(&Dol::parse(&bytes).unwrap(), branch), None);
    }

    #[test]
    fn discovers_guarded_report_handlers_across_an_interrupt_leaf() {
        let words = [
            0x7c9d_2378, // mr r29,r4
            0x9381_0010, // stw r28,16(r1)
            0x7c7c_1b78, // mr r28,r3
            0x8804_0000, // lbz r0,0(r4)
            0x2800_0020, // cmplwi r0,32
            0x4180_003c, // blt reject
            0x2800_0021, // cmplwi r0,33
            0x4181_0034, // bgt reject
            0x4800_0035, // bl interrupt leaf
            0x889d_0000, // lbz r4,0(r29)
            0x3ca0_8002, // lis r5,0x8002
            0x7c7f_1b78, // mr r31,r3
            0x7f83_e378, // mr r3,r28
            0x3804_ffe0, // addi r0,r4,-32
            0x38a5_8040, // addi r5,r5,-32704
            0x5400_103a, // slwi r0,r0,2
            0x7fa4_eb78, // mr r4,r29
            0x7d85_002e, // lwzx r12,r5,r0
            0x7d89_03a6, // mtctr r12
            0x4e80_0421, // bctrl
            0x4e80_0020, // reject
            0x7c60_00a6,
            0x5464_045e,
            0x7c80_0124,
            0x5463_8ffe,
            0x4e80_0020,
            0x4e80_0020, // first callback
            0x4e80_0020, // second callback
        ];
        let branch = TEXT + 76;
        let entries = [TEXT + 104, TEXT + 108];
        let image_bytes = image(&words, &entries);
        let dol = Dol::parse(&image_bytes).unwrap();
        assert_eq!(targets(&dol, branch), Some(entries.to_vec()));
        let generated = crate::translate_dol(&dol, &[]).unwrap();
        for entry in entries {
            assert!(generated.contains(&format!("{entry:#010x} =>")));
        }

        for (index, changed) in [
            (0, move_register(29, 5)),
            (1, move_register(4, 28)),
            (7, 0x4181_0030),  // different rejection target
            (13, 0x3804_ffdf), // subtracts 33 from the guarded range
            (23, 0x9081_0004), // the critical section leaf touches memory
        ] {
            let mut patched = words;
            patched[index] = changed;
            let bytes = image(&patched, &entries);
            assert_eq!(targets(&Dol::parse(&bytes).unwrap(), branch), None);
        }
    }

    #[test]
    fn discovers_callbacks_from_validated_state_action_rows() {
        let words = [
            0x889b_001c,
            0x3c60_8002,
            0x3863_8050,
            0x579c_063e,
            0x3804_ffff,
            0x5400_103a,
            0x5784_083c,
            0x7ca3_002e,
            0x7c65_2214,
            0x8803_0001,
            0x981b_001c,
            0x7c05_20ae,
            0x2800_0002,
            0x4182_0024,
            0x3c80_8002,
            0x5400_15ba,
            0x3884_8040,
            0x7f63_db78,
            0x7d84_002e,
            0x7fa4_eb78,
            0x7d89_03a6,
            0x4e80_0421,
            0x4e80_0020,
            0x4e80_0020,
            0x4e80_0020,
        ];
        let action_entries = [TEXT + 92, TEXT + 96];
        let mut table = [
            action_entries[0],
            action_entries[1],
            0x0002_0201,
            0x0101_0002,
            TABLE + 8,
            TABLE + 12,
        ];
        let bytes = image(&words, &table);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 84), Some(action_entries.to_vec()));
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x8000405c =>"));
        assert!(translated.contains("0x80004060 =>"));

        for (slot, bad_word) in [(2, 0x0302_0201), (3, 0x0100_0002), (4, TABLE + 12)] {
            let original = std::mem::replace(&mut table[slot], bad_word);
            let bytes = image(&words, &table);
            assert_eq!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 84), None);
            table[slot] = original;
        }
    }

    #[test]
    fn discovers_calls_with_a_masked_byte_index_and_constant_base() {
        let words = [
            0x8803_0038, // lbz r0,56(r3)
            0x5400_067e, // clrlwi r0,r0,25
            0x5400_103a, // slwi r0,r0,2
            0x3c60_8002, // lis r3,0x8002
            0x3863_8040, // addi r3,r3,-32704
            0x7d83_002e, // lwzx r12,r3,r0
            0x7d89_03a6, // mtctr r12
            0x4e80_0421, // bctrl
            0x4e80_0020, // return
            0x4e80_0020, // first callback
            0x4e80_0020, // second callback
        ];
        let entries = [TEXT + 36, TEXT + 40];
        let bytes = image(&words, &[entries[0], entries[1], 0xfeed_beef]);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 28), Some(entries.to_vec()));
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x80004024 =>"));
        assert!(translated.contains("0x80004028 =>"));

        let mut invalid = words;
        invalid[4] = 0x3864_8040; // r4 is not the proven address high half
        let bytes = image(&invalid, &entries);
        assert_eq!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 28), None);
    }

    #[test]
    fn discovers_switch_after_independent_local_initializers() {
        let mut words = WORDS.to_vec();
        words.splice(
            1..1,
            [
                0x3960_0000, // li r11,0
                0x9801_000c, // stb r0,12(r1)
                0xb001_0010, // sth r0,16(r1)
            ],
        );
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
    fn discovers_switch_with_index_scaled_before_the_comparison() {
        let words = [
            0x5469_103a, // slwi r9,r3,2
            0x3808_ffc0, // addi r0,r8,-64
            0x2803_0001, // cmplwi r3,1
            0x80aa_05fc, // lwz r5,1532(r10)
            0x900a_05fc, // stw r0,1532(r10)
            0x4181_0020, // bgt default
            0x3c60_8002, // lis r3,0x8002
            0x3863_8040, // addi r3,r3,-32704
            0x7c63_482e, // lwzx r3,r3,r9
            0x7c69_03a6, // mtctr r3
            0x4e80_0420, // bctr
            0x4e80_0020, // first case
            0x4e80_0020, // second case
            0x4e80_0020, // default
        ];
        let entries = [TEXT + 44, TEXT + 48];
        let bytes = image(&words, &entries);
        assert_eq!(
            targets(&Dol::parse(&bytes).unwrap(), TEXT + 40),
            Some(entries.to_vec())
        );
        for (slot, instruction) in [(1, 0x3860_0000), (3, 0x3920_0000), (3, 0x7ca0_0379)] {
            let mut changed = words;
            changed[slot] = instruction;
            let bytes = image(&changed, &entries);
            assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 40).is_none());
        }
    }

    #[test]
    fn discovers_switch_when_table_upper_half_precedes_the_guard() {
        let mut words = [
            0x3c80_8002, // lis r4,0x8002
            0x3920_0001, // li r9,1
            0x2805_0001, // cmplwi r5,1
            0x4181_0020, // bgt default
            0x3864_8040, // addi r3,r4,-32704
            0x54a5_103a, // slwi r5,r5,2
            0x7c63_282e, // lwzx r3,r3,r5
            0x7c69_03a6, // mtctr r3
            0x4e80_0420, // bctr
            0x4e80_0020, // first case
            0x4e80_0020, // second case
            0x4e80_0020, // default
        ];
        let entries = [TEXT + 36, TEXT + 40];
        let bytes = image(&words, &entries);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 32), Some(entries.to_vec()));

        words[1] = 0x3880_0000;
        let bytes = image(&words, &entries);
        assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 32).is_none());
    }

    #[test]
    fn discovers_switch_with_loop_invariant_table_base() {
        let words = [
            0x3ca0_8002, // lis r5,0x8002
            0x4800_0034, // b loop test
            0x80c4_0000, // lwz r6,0(r4)
            0x3806_fff7, // addi r0,r6,-9
            0x2800_0001, // cmplwi r0,1
            0x8124_0004, // lwz r9,4(r4)
            0x4181_001c, // bgt default
            0x38c5_8040, // addi r6,r5,-32704
            0x5400_103a, // slwi r0,r0,2
            0x7cc6_002e, // lwzx r6,r6,r0
            0x7cc9_03a6, // mtctr r6
            0x4e80_0420, // bctr
            0x4800_0004, // first case
            0x3884_0010, // second case and default
            0x8004_0000, // lwz r0,0(r4)
            0x2c00_00ff, // cmpwi r0,255
            0x4082_ffc8, // bne loop body
            0x4e80_0020, // blr
        ];
        let entries = [TEXT + 48, TEXT + 52];
        let bytes = image(&words, &entries);
        let dol = Dol::parse(&bytes).unwrap();
        assert_eq!(targets(&dol, TEXT + 44), Some(entries.to_vec()));
        let translated = crate::translate_dol(&dol, &[]).unwrap();
        assert!(translated.contains("0x80004030 =>"));

        for (slot, opcode) in [
            (0, 0x3cc0_8002),  // constant loaded into another register
            (5, 0x80a4_0004),  // base overwritten before the dispatch
            (12, 0x38a0_0000), // base overwritten on a case path
            (16, 0x4082_ffcc), // backedge enters at a different address
        ] {
            let mut changed = words;
            changed[slot] = opcode;
            let bytes = image(&changed, &entries);
            assert!(targets(&Dol::parse(&bytes).unwrap(), TEXT + 44).is_none());
        }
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
