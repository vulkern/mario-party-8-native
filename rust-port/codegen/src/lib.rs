//! A small PowerPC 750 code generator. Its output is stand-alone Rust source.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write};

use mp8_disc::loader::Dol;

mod code_pointer;
mod jump_table;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Empty,
    UnalignedBase(u32),
    PartialInstruction(usize),
    AddressOverflow,
    RootOutsideText(u32),
    InvalidTextSection(u32),
    OverlappingText(u32),
    InvalidLinkedText(u32),
    OverlappingLinkedText(u32),
    Unsupported { address: u32, word: u32 },
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Empty => formatter.write_str("no PowerPC instructions"),
            Self::UnalignedBase(base) => write!(formatter, "unaligned code base {base:#010x}"),
            Self::PartialInstruction(bytes) => {
                write!(
                    formatter,
                    "{bytes} bytes cannot hold whole PowerPC instructions"
                )
            }
            Self::AddressOverflow => {
                formatter.write_str("code extends past the 32-bit address space")
            }
            Self::RootOutsideText(address) => {
                write!(formatter, "code entry {address:#010x} is outside DOL text")
            }
            Self::InvalidTextSection(address) => {
                write!(formatter, "invalid DOL text section at {address:#010x}")
            }
            Self::OverlappingText(address) => {
                write!(formatter, "overlapping DOL text section at {address:#010x}")
            }
            Self::InvalidLinkedText(address) => {
                write!(formatter, "invalid linked text range at {address:#010x}")
            }
            Self::OverlappingLinkedText(address) => {
                write!(
                    formatter,
                    "linked text overlaps DOL memory at {address:#010x}"
                )
            }
            Self::Unsupported { address, word } => {
                write!(
                    formatter,
                    "unsupported instruction {word:#010x} at {address:#010x}"
                )
            }
        }
    }
}

impl std::error::Error for Error {}

/// Translate a contiguous sequence of big-endian PPC words at `base`.
///
/// Output owns its definition of CPU state and the exported `run` function.
/// All instructions must belong to the modeled subset. A branch out of the
/// region is a normal exit, so a caller can dispatch to another region.
pub fn translate(bytes: &[u8], base: u32) -> Result<String, Error> {
    if bytes.is_empty() {
        return Err(Error::Empty);
    }
    if base & 3 != 0 {
        return Err(Error::UnalignedBase(base));
    }
    if bytes.len() & 3 != 0 {
        return Err(Error::PartialInstruction(bytes.len()));
    }
    let last_byte = u32::try_from(bytes.len() - 1).map_err(|_| Error::AddressOverflow)?;
    base.checked_add(last_byte).ok_or(Error::AddressOverflow)?;

    let mut source = module_start();
    for (index, chunk) in bytes.chunks_exact(4).enumerate() {
        let address = base + (index * 4) as u32;
        let word = u32::from_be_bytes(chunk.try_into().unwrap());
        let mut body = String::new();
        let falls_through = emit(&mut body, address, word)?;
        write_arm(&mut source, address, &body, falls_through);
    }
    dispatcher_end(&mut source);
    Ok(source)
}

/// Generate a Rust dispatcher for instructions reachable from the DOL entry and
/// additional roots. Unsupported instructions terminate discovery on that path
/// and return a diagnostic if executed. Bounded absolute switch tables and
/// initialized virtual method tables contribute their targets automatically.
/// Other indirect targets can be added as roots.
pub fn translate_dol(dol: &Dol<'_>, roots: &[u32]) -> Result<String, Error> {
    let code = reachable_dol_code(dol, roots)?;
    paged_source(
        code.into_iter()
            .map(|(pc, instruction)| Ok((pc, instruction, None))),
    )
}

/// Translate relocated PowerPC sections at their observed guest addresses.
/// The guest linker owns mapping and relocations. Every compiled linked word
/// is verified against guest instruction memory when executed. Sections from
/// different snapshots may share addresses, with live instructions selecting
/// the compiled version at each shared address.
pub fn translate_dol_linked_text(
    dol: &Dol<'_>,
    roots: &[u32],
    sections: &[(u32, &[u8])],
) -> Result<String, Error> {
    let mut dol_roots: BTreeSet<_> = roots.iter().copied().collect();
    let linked = compile_linked_text(dol, sections)?;
    for &(pc, word) in linked.keys() {
        let target = match word >> 26 {
            16 => Some(branch_target(pc, word, 0xfffc, 16)),
            18 => Some(branch_target(pc, word, 0x03ff_fffc, 26)),
            _ => None,
        };
        if let Some(target) = target
            && dol.text_range(target, 4).is_ok()
        {
            dol_roots.insert(target);
        }
    }
    let dol_roots: Vec<_> = dol_roots.into_iter().collect();
    let mut code: BTreeMap<_, _> = linked
        .into_iter()
        .map(|((pc, word), instruction)| ((pc, Some(word)), instruction))
        .collect();
    code.extend(
        reachable_dol_code(dol, &dol_roots)?
            .into_iter()
            .map(|(pc, instruction)| ((pc, None), instruction)),
    );
    paged_source(
        code.into_iter()
            .map(|((pc, expected), instruction)| Ok((pc, instruction, expected))),
    )
}

type LinkedInstructions = BTreeMap<(u32, u32), InstructionBody>;

fn compile_linked_text(
    dol: &Dol<'_>,
    sections: &[(u32, &[u8])],
) -> Result<LinkedInstructions, Error> {
    let mut code = BTreeMap::new();
    for &(base, bytes) in sections {
        let size = u32::try_from(bytes.len()).map_err(|_| Error::InvalidLinkedText(base))?;
        let end = base
            .checked_add(size)
            .ok_or(Error::InvalidLinkedText(base))?;
        if size == 0
            || (base | size) & 3 != 0
            || ![(0x8000_0000, 0x8180_0000), (0x9000_0000, 0x9400_0000)]
                .into_iter()
                .any(|(start, limit)| base >= start && end <= limit)
        {
            return Err(Error::InvalidLinkedText(base));
        }
        if dol.overlaps_loaded_memory(base, size) {
            return Err(Error::OverlappingLinkedText(base));
        }
        for (index, bytes) in bytes.chunks_exact(4).enumerate() {
            let pc = base + (index * 4) as u32;
            let word = u32::from_be_bytes(bytes.try_into().unwrap());
            let std::collections::btree_map::Entry::Vacant(entry) = code.entry((pc, word)) else {
                continue;
            };
            entry.insert(compile_instruction(pc, word)?);
        }
    }
    Ok(code)
}

type InstructionBody = Result<(String, bool), u32>;

fn reachable_dol_code(
    dol: &Dol<'_>,
    roots: &[u32],
) -> Result<BTreeMap<u32, InstructionBody>, Error> {
    let mut pending: BTreeSet<u32> = roots.iter().copied().chain([dol.entry()]).collect();
    for &address in &pending {
        if dol.text_range(address, 4).is_err() {
            return Err(Error::RootOutsideText(address));
        }
    }
    let mut seen = BTreeSet::new();
    let mut code = BTreeMap::new();
    let small_data_anchors = code_pointer::small_data_anchors(dol);
    while let Some(address) = pending.pop_first() {
        if !seen.insert(address) {
            continue;
        }
        let Ok(bytes) = dol.text_range(address, 4) else {
            continue;
        };
        let word = u32::from_be_bytes(bytes.try_into().unwrap());
        let mut body = String::new();
        match emit(&mut body, address, word) {
            Ok(falls_through) => {
                if falls_through
                    || word == 0x4400_0002
                    || word & 0xfc1f_ffff == 0x7c00_0124
                    || word & 1 != 0 && matches!(word >> 26, 16 | 18 | 19)
                {
                    pending.insert(address.wrapping_add(4));
                }
                match word >> 26 {
                    16 => {
                        pending.insert(branch_target(address, word, 0xfffc, 16));
                    }
                    18 => {
                        pending.insert(branch_target(address, word, 0x03ff_fffc, 26));
                    }
                    19 if word & !1 == 0x4e80_0420 => {
                        if let Some(targets) = jump_table::targets(dol, address) {
                            pending.extend(targets);
                        }
                        if word & 1 != 0
                            && let Some(targets) = jump_table::constructor_targets(dol, address)
                        {
                            pending.extend(targets);
                        }
                    }
                    14 => {
                        if let Some(anchors) = small_data_anchors
                            && let Some(targets) =
                                code_pointer::small_data_targets(dol, address, word, anchors)
                        {
                            pending.extend(targets);
                        }
                    }
                    15 => pending.extend(code_pointer::targets(dol, address, word)),
                    _ => {}
                }
                code.insert(address, Ok((body, falls_through)));
            }
            Err(Error::Unsupported { .. }) => {
                code.insert(address, Err(word));
            }
            Err(error) => return Err(error),
        }
    }

    Ok(code)
}

/// Translate every whole instruction in the DOL's executable sections.
/// An unrecognized instruction remains a runtime diagnostic at its address.
pub fn translate_dol_all_text(dol: &Dol<'_>, roots: &[u32]) -> Result<String, Error> {
    translate_all_text(dol, roots, BTreeMap::new())
}

/// Translate all DOL text along with verified, relocated linked sections.
/// Linked words and variants are checked against live guest memory as in
/// [`translate_dol_linked_text`].
pub fn translate_dol_all_text_linked_text(
    dol: &Dol<'_>,
    roots: &[u32],
    sections: &[(u32, &[u8])],
) -> Result<String, Error> {
    translate_all_text(dol, roots, compile_linked_text(dol, sections)?)
}

fn translate_all_text(
    dol: &Dol<'_>,
    roots: &[u32],
    linked: LinkedInstructions,
) -> Result<String, Error> {
    for address in roots.iter().copied().chain([dol.entry()]) {
        if dol.text_range(address, 4).is_err() {
            return Err(Error::RootOutsideText(address));
        }
    }
    let mut sections: Vec<_> = dol.text_sections().collect();
    sections.sort_unstable_by_key(|&(address, _)| address);
    let mut end = 0;
    let mut executable = Vec::with_capacity(sections.len());
    for (address, size) in sections {
        if address < end {
            return Err(Error::OverlappingText(address));
        }
        end = address
            .checked_add(u32::try_from(size).map_err(|_| Error::AddressOverflow)?)
            .ok_or(Error::AddressOverflow)?;
        let bytes = dol
            .text_range(address, size)
            .map_err(|_| Error::InvalidTextSection(address))?;
        executable.push((address, bytes));
    }
    let mut dol_words = executable
        .into_iter()
        .flat_map(|(start, bytes)| {
            bytes
                .chunks_exact(4)
                .enumerate()
                .map(move |(index, bytes)| {
                    let address = start + (index * 4) as u32;
                    let instruction = u32::from_be_bytes(bytes.try_into().unwrap());
                    (address, instruction)
                })
        })
        .peekable();
    let mut linked = linked.into_iter().peekable();
    // Validated linked sections cannot overlap loaded DOL memory. Merge in
    // guest-address order without retaining generated bodies for all DOL words.
    paged_source(std::iter::from_fn(|| {
        if let Some(&((linked_pc, _), _)) = linked.peek()
            && dol_words
                .peek()
                .is_none_or(|&(dol_pc, _)| linked_pc < dol_pc)
        {
            let ((pc, expected), instruction) = linked.next().unwrap();
            return Some(Ok((pc, instruction, Some(expected))));
        }
        dol_words.next().map(|(pc, word)| {
            compile_instruction(pc, word).map(|instruction| (pc, instruction, None))
        })
    }))
}

fn compile_instruction(address: u32, word: u32) -> Result<InstructionBody, Error> {
    let mut body = String::new();
    match emit(&mut body, address, word) {
        Ok(falls_through) => Ok(Ok((body, falls_through))),
        Err(Error::Unsupported { .. }) => Ok(Err(word)),
        Err(error) => Err(error),
    }
}

type CompiledInstruction = (u32, InstructionBody, Option<u32>);

fn paged_source(
    code: impl IntoIterator<Item = Result<CompiledInstruction, Error>>,
) -> Result<String, Error> {
    // Keep rustc from lowering an entire title-sized match as one function.
    const PAGE_SHIFT: u32 = 12;
    const PAGE_MASK: u32 = (1 << PAGE_SHIFT) - 1;
    // Put each 64 KiB address range in its own Rust module so incremental
    // rustc can compile its specialized page functions in a separate unit.
    const GROUP_SHIFT: u32 = 4;
    let mut source = module_header();
    let mut pages: Vec<u32> = Vec::new();
    let mut occupied = [0u64; (1 << PAGE_SHIFT) / (4 * u64::BITS as usize)];
    let mut code = code.into_iter().peekable();
    while let Some(entry) = code.next() {
        let (address, instruction, expected) = entry?;
        let page = address >> PAGE_SHIFT;
        if pages.last() != Some(&page) {
            let group = page >> GROUP_SHIFT;
            let previous_group = pages.last().map(|page| page >> GROUP_SHIFT);
            if let Some(&previous) = pages.last() {
                finish_page(&mut source, previous, &occupied);
                occupied.fill(0);
            }
            if previous_group != Some(group) {
                if previous_group.is_some() {
                    source.push_str("}\n");
                }
                writeln!(source, "mod group_{group:x} {{\nuse super::*;").unwrap();
            }
            pages.push(page);
            writeln!(source, "#[allow(unused_variables)]
pub(super) fn page_{page:x}(state: &mut State, bus: &mut impl Bus, budget: &mut usize, first_address: u32) -> Exit {{
    let mut checked_address = Some(first_address);
    loop {{
        let code_address = if let Some(address) = checked_address.take() {{
            address
        }} else {{
            state.poll_async_exceptions(bus, *budget);
            if state.at_exception_vector() {{ return Exit::Outside(state.pc); }}
            state.code_address(bus)
        }};
        if *budget == 0 {{
            let slot = ((code_address & {PAGE_MASK:#x}) >> 2) as usize;
            return if code_address >> {PAGE_SHIFT} == {page:#x}
                && code_address & 3 == 0
                && (OCCUPIED_{page:X}[slot / 64] >> (slot % 64)) & 1 != 0
            {{
                Exit::Budget
            }} else {{
                Exit::Outside(state.pc)
            }};
        }}
        match code_address {{").unwrap();
        }
        // All DOL text and linked snapshots contain aligned PowerPC words.
        debug_assert_eq!(address & 3, 0);
        let slot = ((address & PAGE_MASK) >> 2) as usize;
        occupied[slot / 64] |= 1 << (slot % 64);
        write_arm_start(&mut source, address);
        let same_address = |entry: &Result<CompiledInstruction, Error>| matches!(entry, Ok((next, _, Some(_))) if *next == address);
        if let Some(word) = expected
            && code.peek().is_some_and(same_address)
        {
            writeln!(
                source,
                "                match bus.fetch_instruction({address:#010x}) {{"
            )
            .unwrap();
            write_linked_variant(&mut source, word, instruction);
            while let Some(Ok((_, instruction, Some(word)))) = code.next_if(same_address) {
                write_linked_variant(&mut source, word, instruction);
            }
            source.push_str("                    _ => return Exit::StaleLinkedText(state.pc),\n                }\n");
        } else {
            if let Some(word) = expected {
                writeln!(source, "                if bus.fetch_instruction({address:#010x}) != Some({word:#010x}) {{ return Exit::StaleLinkedText(state.pc); }}").unwrap();
            }
            write_compiled_body(&mut source, instruction);
        }
        source.push_str("            }\n");
    }
    if let Some(&page) = pages.last() {
        finish_page(&mut source, page, &occupied);
        source.push_str("}\n");
    }
    write_run_start(&mut source);
    // The current boundary was already polled when a page returns Outside.
    // Only initial entry and execution of an exception instruction need a poll
    // here. An in-page boundary is polled by the page executor.
    source.push_str("    state.poll_async_exceptions(bus, *budget);\n    loop {\n");
    write_exception_dispatch(&mut source, true);
    writeln!(
        source,
        "        let code_address = state.code_address(bus);\n        let page = code_address >> {PAGE_SHIFT};\n        let result = match page {{"
    )
    .unwrap();
    for page in pages {
        let group = page >> GROUP_SHIFT;
        writeln!(
            source,
            "            {page:#x} => group_{group:x}::page_{page:x}(state, bus, budget, code_address),"
        )
        .unwrap();
    }
    writeln!(source, "            _ => return Exit::Outside(state.pc),\n        }};\n        match result {{\n            Exit::Outside(_) if state.at_exception_vector() || state.code_address(bus) >> {PAGE_SHIFT} != page => continue,\n            _ => return result,\n        }}\n    }}\n}}").unwrap();
    Ok(source)
}

fn finish_page(source: &mut String, page: u32, occupied: &[u64]) {
    dispatcher_end(source);
    writeln!(
        source,
        "const OCCUPIED_{page:X}: [u64; {}] = {occupied:?};",
        occupied.len()
    )
    .unwrap();
}

#[cfg(test)]
#[test]
fn paged_source_groups_neighboring_pages_by_address() {
    let addresses = [0x8000_e000, 0x8000_fffc, 0x8001_0000, 0x8003_0000];
    let source = paged_source(
        addresses
            .into_iter()
            .map(|address| Ok((address, compile_instruction(address, 0x6000_0000)?, None))),
    )
    .unwrap();

    assert_eq!(source.matches("mod group_").count(), 3);
    assert!(source.contains("0x8000e => group_8000::page_8000e("));
    assert!(source.contains("0x8000f => group_8000::page_8000f("));
    assert!(source.contains("0x80010 => group_8001::page_80010("));
    assert!(source.contains("0x80030 => group_8003::page_80030("));
}

#[cfg(test)]
#[test]
fn paged_empty_budget_marks_unsupported_and_linked_addresses() {
    let source = paged_source([
        Ok((0x8000_4000, Err(0x4400_0000), None)),
        Ok((0x8000_4008, Ok((String::new(), true)), Some(0x6000_0000))),
        Ok((0x8000_4008, Err(0x4400_0000), Some(0x4400_0000))),
        Ok((0x8000_4ffc, Ok((String::new(), true)), None)),
        Ok((0x8000_5004, Ok((String::new(), true)), None)),
    ])
    .unwrap();
    let mut first_page = [0u64; 16];
    first_page[0] = 0b101;
    first_page[15] = 1 << 63;
    let mut next_page = [0u64; 16];
    next_page[0] = 0b10;
    assert!(source.contains(&format!("const OCCUPIED_80004: [u64; 16] = {first_page:?};")));
    assert!(source.contains(&format!("const OCCUPIED_80005: [u64; 16] = {next_page:?};")));
}

fn module_header() -> String {
    let mut source = String::from("// Generated by wii-ppc-rust.\n");
    source.push_str(include_str!("module.rs.txt"));
    source.push_str(include_str!("floating.rs.txt"));
    source.push_str(include_str!("arithmetic.rs.txt"));
    source.push_str(include_str!("exceptions.rs.txt"));
    source
}

fn module_start() -> String {
    let mut source = module_header();
    write_run_start(&mut source);
    source.push_str("    loop {\n");
    write_exception_dispatch(&mut source, false);
    source.push_str("        match state.code_address(bus) {\n");
    source
}

fn write_run_start(source: &mut String) {
    source.push_str(concat!(
        "\n#[allow(dead_code)]\n",
        "pub fn run_with_bus(state: &mut State, bus: &mut impl Bus, mut budget: usize) -> Exit {\n",
        "    run_with_bus_remaining(state, bus, &mut budget)\n",
        "}\n\n",
        "/// Execute with an in/out instruction budget and report the unused slots on exit.\n",
        "/// Budget slots are not a count of retired instructions when an operation faults.\n",
        "#[allow(unused_variables, unused_mut)]\n",
        "pub fn run_with_bus_remaining(state: &mut State, bus: &mut impl Bus, budget: &mut usize) -> Exit {\n",
    ));
}

fn write_exception_dispatch(source: &mut String, boundary_already_polled: bool) {
    if !boundary_already_polled {
        source.push_str("        state.poll_async_exceptions(bus, *budget);\n");
    }
    source.push_str(concat!(
        "        if state.at_exception_vector() {\n",
        "            if let Err(exit) = step_exception_vector(state, bus, budget) { return exit; }\n",
    ));
    if boundary_already_polled {
        source.push_str("            state.poll_async_exceptions(bus, *budget);\n");
    }
    source.push_str("            continue;\n        }\n");
}

fn write_arm(source: &mut String, address: u32, body: &str, falls_through: bool) {
    write_arm_start(source, address);
    source.push_str("                if *budget == 0 { return Exit::Budget; }\n");
    write_arm_body(source, body, falls_through);
    source.push_str("            }\n");
}

fn write_arm_start(source: &mut String, address: u32) {
    writeln!(source, "            {address:#010x} => {{").unwrap();
}

fn write_linked_variant(source: &mut String, word: u32, instruction: InstructionBody) {
    writeln!(source, "                    Some({word:#010x}) => {{").unwrap();
    let start = source.len();
    write_compiled_body(source, instruction);
    let body = source.split_off(start);
    for line in body.split_inclusive('\n') {
        source.push_str("        ");
        source.push_str(line);
    }
    source.push_str("                    }\n");
}

fn write_compiled_body(source: &mut String, instruction: InstructionBody) {
    match instruction {
        Ok((body, falls_through)) => write_arm_body(source, &body, falls_through),
        Err(word) => {
            writeln!(
                source,
                "                return Exit::Unsupported {{ pc: state.pc, word: {word:#010x} }};"
            )
            .unwrap();
        }
    }
}

fn write_arm_body(source: &mut String, body: &str, falls_through: bool) {
    source.push_str("                *budget -= 1;\n");
    source.push_str(body);
    if falls_through {
        source.push_str("                state.pc = state.pc.wrapping_add(4);\n");
    }
}

fn dispatcher_end(source: &mut String) {
    source.push_str("            _ => return Exit::Outside(state.pc),\n        }\n    }\n}\n");
}

fn emit(source: &mut String, address: u32, word: u32) -> Result<bool, Error> {
    let opcode = word >> 26;
    let rs = (word >> 21) & 31;
    let ra = (word >> 16) & 31;
    let rb = (word >> 11) & 31;
    let extended = (word >> 1) & 1023;
    let arithmetic = extended & 511;
    let immediate = word as u16;
    let signed = (immediate as i16 as i32) as u32;
    let base = if ra == 0 {
        "0u32".into()
    } else {
        format!("state.r[{ra}]")
    };
    let indexed_transfer = match extended & !32 {
        23 => Some(32),  // lwzx
        87 => Some(34),  // lbzx
        151 => Some(36), // stwx
        215 => Some(38), // stbx
        279 => Some(40), // lhzx
        343 => Some(42), // lhax
        407 => Some(44), // sthx
        535 => Some(48), // lfsx
        599 => Some(50), // lfdx
        663 => Some(52), // stfsx
        727 => Some(54), // stfdx
        _ => None,
    }
    .filter(|_| opcode == 31 && word & 1 == 0)
    .map(|operation| operation | ((extended >> 5) & 1));

    macro_rules! line {
        ($($args:tt)*) => {{
            source.push_str("                ");
            writeln!(source, $($args)*).unwrap();
        }};
    }

    match opcode {
        17 if word == 0x4400_0002 => {
            line!("state.enter_system_call(state.pc.wrapping_add(4));");
            line!("continue;");
            return Ok(false);
        }
        7 => line!("state.r[{rs}] = state.r[{ra}].wrapping_mul({signed:#010x});"),
        8 => {
            line!("let (result, borrow) = {signed:#010x}_u32.overflowing_sub(state.r[{ra}]);");
            line!("state.r[{rs}] = result;");
            line!("state.carry = !borrow;");
        }
        12 | 13 => {
            line!("let (result, carry) = state.r[{ra}].overflowing_add({signed:#010x});");
            line!("state.r[{rs}] = result;");
            line!("state.carry = carry;");
            if opcode == 13 {
                emit_compare(source, 0, "result as i32", "0");
            }
        }
        14 => line!("state.r[{rs}] = {base}.wrapping_add({signed:#010x});"),
        15 => line!(
            "state.r[{rs}] = {base}.wrapping_add({:#010x});",
            signed << 16
        ),
        20 | 21 | 23 => {
            let mb = (word >> 6) & 31;
            let me = (word >> 1) & 31;
            let left = u32::MAX >> mb;
            let right = u32::MAX << (31 - me);
            let mask = if mb <= me { left & right } else { left | right };
            let shift = if opcode == 23 {
                format!("state.r[{rb}]")
            } else {
                rb.to_string()
            };
            line!("let rotated = state.r[{rs}].rotate_left({shift});");
            if opcode == 20 {
                line!(
                    "state.r[{ra}] = (state.r[{ra}] & !{mask:#010x}) | (rotated & {mask:#010x});"
                );
            } else {
                line!("state.r[{ra}] = rotated & {mask:#010x};");
            }
            if word & 1 != 0 {
                emit_compare(source, 0, &format!("state.r[{ra}] as i32"), "0");
            }
        }
        24..=29 => {
            let value = u32::from(immediate) << (16 * (opcode & 1));
            let op = if opcode < 26 {
                "|"
            } else if opcode < 28 {
                "^"
            } else {
                "&"
            };
            line!("state.r[{ra}] = state.r[{rs}] {op} {value:#010x};");
            if opcode >= 28 {
                emit_compare(source, 0, &format!("state.r[{ra}] as i32"), "0");
            }
        }
        // The reserved and 64-bit L bits must both be zero on this 32-bit target.
        10 if rs & 3 == 0 => emit_compare(
            source,
            rs >> 2,
            &format!("state.r[{ra}]"),
            &format!("{immediate}u32"),
        ),
        11 if rs & 3 == 0 => emit_compare(
            source,
            rs >> 2,
            &format!("state.r[{ra}] as i32"),
            &format!("{}i32", immediate as i16),
        ),
        31 if matches!(
            arithmetic,
            8 | 10 | 40 | 104 | 136 | 138 | 200 | 202 | 232 | 234 | 266
        ) =>
        {
            let unary = matches!(arithmetic, 104 | 200 | 202 | 232 | 234);
            if unary && rb != 0 {
                return Err(Error::Unsupported { address, word });
            }
            let subtract = matches!(arithmetic, 8 | 40 | 104 | 136 | 200 | 232);
            let right = match arithmetic {
                104 | 200 | 202 => "0u32".to_string(),
                232 | 234 => "u32::MAX".to_string(),
                _ => format!("state.r[{rb}]"),
            };
            let input_carry = match arithmetic {
                8 | 40 | 104 => "1",
                10 | 266 => "0",
                _ => "u64::from(state.carry)",
            };
            let invert = if subtract { "!" } else { "" };
            line!("let left = {invert}state.r[{ra}];");
            line!("let right = {right};");
            line!("let sum = u64::from(left) + u64::from(right) + {input_carry};");
            line!("let result = sum as u32;");
            line!("state.r[{rs}] = result;");
            if !matches!(arithmetic, 40 | 104 | 266) {
                line!("state.carry = sum >> 32 != 0;");
            }
            if extended & 512 != 0 {
                line!("state.overflow = ((left ^ result) & (right ^ result)) >> 31 != 0;");
                line!("state.summary_overflow |= state.overflow;");
            }
            if word & 1 != 0 {
                emit_compare(source, 0, "result as i32", "0");
            }
        }
        31 if matches!(extended, 11 | 75) || matches!(arithmetic, 235 | 459 | 491) => {
            match arithmetic {
                11 => line!(
                    "let result = ((u64::from(state.r[{ra}]) * u64::from(state.r[{rb}])) >> 32) as u32;"
                ),
                75 => line!(
                    "let result = ((i64::from(state.r[{ra}] as i32) * i64::from(state.r[{rb}] as i32)) >> 32) as u32;"
                ),
                235 => {
                    line!(
                        "let (product, overflowed) = (state.r[{ra}] as i32).overflowing_mul(state.r[{rb}] as i32);"
                    );
                    line!("let result = product as u32;");
                }
                459 => {
                    line!("let quotient = state.r[{ra}].checked_div(state.r[{rb}]);");
                    line!("let overflowed = quotient.is_none();");
                    line!("let result = quotient.unwrap_or(0);");
                }
                491 => {
                    line!("let dividend = state.r[{ra}] as i32;");
                    line!("let quotient = dividend.checked_div(state.r[{rb}] as i32);");
                    line!("let overflowed = quotient.is_none();");
                    line!(
                        "let result = quotient.unwrap_or(if dividend < 0 {{ -1 }} else {{ 0 }}) as u32;"
                    );
                }
                _ => unreachable!(),
            }
            line!("state.r[{rs}] = result;");
            if extended & 512 != 0 {
                line!("state.overflow = overflowed;");
                line!("state.summary_overflow |= overflowed;");
            }
            if word & 1 != 0 {
                emit_compare(source, 0, "result as i32", "0");
            }
        }
        19 | 31 if matches!(word, 0x4c00_012c | 0x7c00_04ac | 0x7c00_06ac) => {
            let operation = match word {
                0x4c00_012c => "SynchronizeInstructions",
                0x7c00_04ac => "Synchronize",
                _ => "OrderDeviceAccess",
            };
            line!("bus.maintain_memory(Maintenance::{operation});");
        }
        31 if matches!(extended, 54 | 86 | 246 | 278 | 470 | 758 | 982)
            && word & 1 == 0
            && rs == 0 =>
        {
            let operation = match extended {
                54 => "StoreDataBlock",
                86 => "FlushDataBlock",
                246 => "PrefetchForStore",
                278 => "Prefetch",
                470 => "InvalidateDataBlock",
                758 => "AllocateDataBlock",
                982 => "InvalidateInstructionBlock",
                _ => unreachable!(),
            };
            line!(
                "bus.maintain_memory(Maintenance::{operation}({base}.wrapping_add(state.r[{rb}])));"
            );
        }
        4 | 31 if extended == 1014 && word & 1 == 0 && rs == 0 => {
            let locked = opcode == 4;
            line!("let address = {base}.wrapping_add(state.r[{rb}]) & !31;");
            line!("if !bus.zero_cache_block(address, {locked}) {{");
            line!("    return Exit::Memory {{ pc: state.pc, address, bytes: 32 }};");
            line!("}}");
        }
        31 if extended == 83 && word & 0x001f_f801 == 0 => {
            line!("state.r[{rs}] = state.msr;");
        }
        31 if extended == 146 && word & 0x001f_f801 == 0 => {
            line!("state.msr = state.r[{rs}];");
            line!("state.pc = state.pc.wrapping_add(4);");
            line!("bus.machine_state_changed(state);");
            line!("continue;");
            return Ok(false);
        }
        31 if matches!(extended, 339 | 371 | 467) && word & 1 == 0 => {
            let number = (rb << 5) | ra;
            if extended == 371 && !matches!(number, 268 | 269) {
                return Err(Error::Unsupported { address, word });
            }
            match (extended, number) {
                (339, 1) => line!("state.r[{rs}] = state.xer();"),
                (339, 8) => line!("state.r[{rs}] = state.lr;"),
                (339, 9) => line!("state.r[{rs}] = state.ctr;"),
                (339, 26) => line!("state.r[{rs}] = state.srr0;"),
                (339, 27) => line!("state.r[{rs}] = state.srr1;"),
                (467, 1) => line!("state.set_xer(state.r[{rs}]);"),
                (467, 8) => line!("state.lr = state.r[{rs}];"),
                (467, 9) => line!("state.ctr = state.r[{rs}];"),
                (467, 26) => line!("state.srr0 = state.r[{rs}];"),
                (467, 27) => line!("state.srr1 = state.r[{rs}];"),
                (339 | 371, _) => {
                    line!("let Some(value) = bus.read_spr({number}) else {{");
                    line!(
                        "    return Exit::SpecialRegister {{ pc: state.pc, number: {number}, write: false }};"
                    );
                    line!("}};");
                    line!("state.r[{rs}] = value;");
                }
                _ => {
                    line!("if !bus.write_spr({number}, state.r[{rs}]) {{");
                    line!(
                        "    return Exit::SpecialRegister {{ pc: state.pc, number: {number}, write: true }};"
                    );
                    line!("}}");
                }
            }
        }
        31 if extended == 512 && rs & 3 == 0 && word & 0x001f_f801 == 0 => {
            let shift = 28 - (rs >> 2) * 4;
            line!("let field = state.xer() >> 28;");
            line!(
                "state.cr = (state.cr & !{:#010x}) | (field << {shift});",
                15u32 << shift
            );
            line!("state.set_xer(state.xer() & 0x0000_ff7f);");
        }
        31 if extended == 19 && word & 0x001f_f801 == 0 => {
            line!("state.r[{rs}] = state.cr;");
        }
        31 if extended == 144 && word & 0x0010_0801 == 0 => {
            let fields = (word >> 12) & 0xff;
            let mask = (0..8)
                .filter(|&i| fields & (1 << i) != 0)
                .fold(0u32, |mask, i| mask | (0xf << (i * 4)));
            if mask != 0 {
                line!("state.cr = (state.cr & !{mask:#010x}) | (state.r[{rs}] & {mask:#010x});");
            }
        }
        31 if matches!(extended, 0 | 32) && rs & 3 == 0 && word & 1 == 0 => {
            let suffix = if extended == 0 { " as i32" } else { "" };
            emit_compare(
                source,
                rs >> 2,
                &format!("state.r[{ra}]{suffix}"),
                &format!("state.r[{rb}]{suffix}"),
            );
        }
        31 if matches!(extended, 24 | 26 | 536 | 792 | 824 | 922 | 954) => {
            if matches!(extended, 26 | 922 | 954) && rb != 0 {
                return Err(Error::Unsupported { address, word });
            }
            line!("let value = state.r[{rs}];");
            match extended {
                24 | 536 => {
                    let op = if extended == 24 {
                        "checked_shl"
                    } else {
                        "checked_shr"
                    };
                    line!("let result = value.{op}(state.r[{rb}] & 63).unwrap_or(0);");
                }
                792 | 824 => {
                    let amount = if extended == 824 {
                        format!("{rb}u32")
                    } else {
                        format!("state.r[{rb}] & 63")
                    };
                    line!("let amount = {amount};");
                    line!("let result = ((value as i32) >> amount.min(31)) as u32;");
                    line!(
                        "state.carry = (value as i32) < 0 && (amount >= 32 || result.wrapping_shl(amount) != value);"
                    );
                }
                26 => line!("let result = value.leading_zeros();"),
                922 => line!("let result = value as i16 as u32;"),
                954 => line!("let result = value as i8 as u32;"),
                _ => unreachable!(),
            }
            line!("state.r[{ra}] = result;");
            if word & 1 != 0 {
                emit_compare(source, 0, "result as i32", "0");
            }
        }
        31 if matches!(extended, 28 | 60 | 124 | 284 | 316 | 412 | 444 | 476) => {
            let left = format!("state.r[{rs}]");
            let right = format!("state.r[{rb}]");
            let value = match extended {
                28 => format!("{left} & {right}"),
                60 => format!("{left} & !{right}"),
                124 => format!("!({left} | {right})"),
                284 => format!("!({left} ^ {right})"),
                316 => format!("{left} ^ {right}"),
                412 => format!("{left} | !{right}"),
                444 => format!("{left} | {right}"),
                476 => format!("!({left} & {right})"),
                _ => unreachable!(),
            };
            line!("state.r[{ra}] = {value};");
            if word & 1 != 0 {
                emit_compare(source, 0, &format!("state.r[{ra}] as i32"), "0");
            }
        }
        31..=45 if opcode != 31 || matches!(indexed_transfer, Some(32..=45)) => {
            let transfer = indexed_transfer.unwrap_or(opcode);
            let operation = transfer & !1;
            let update = transfer & 1 != 0;
            let load = matches!(operation, 32 | 34 | 40 | 42);
            if update && (ra == 0 || (load && ra == rs)) {
                return Err(Error::Unsupported { address, word });
            }
            let bytes = match operation {
                32 | 36 => 4,
                34 | 38 => 1,
                _ => 2,
            };
            let offset = if opcode == 31 {
                format!("state.r[{rb}]")
            } else {
                format!("{signed:#010x}")
            };
            line!("let address = {base}.wrapping_add({offset});");
            if load {
                let signed = operation == 42;
                line!(
                    "if let Err(exit) = load_integer::<{bytes}, {signed}>(state, bus, address, {rs}) {{ return exit; }}"
                );
            } else {
                line!(
                    "if let Err(exit) = store_integer::<{bytes}>(state, bus, address, {rs}) {{ return exit; }}"
                );
            }
            if update {
                line!("state.r[{ra}] = address;");
            }
        }
        46 | 47 => {
            if opcode == 46 && ra >= rs {
                return Err(Error::Unsupported { address, word });
            }
            let load = opcode == 46;
            line!("let address = {base}.wrapping_add({signed:#010x});");
            line!(
                "if let Err(exit) = transfer_words::<{load}>(state, bus, address, {rs}) {{ return exit; }}"
            );
        }
        48..=55 | 31 if opcode != 31 || matches!(indexed_transfer, Some(48..=55)) => {
            let transfer = indexed_transfer.unwrap_or(opcode);
            let update = transfer & 1 != 0;
            if update && ra == 0 {
                return Err(Error::Unsupported { address, word });
            }
            let load = transfer & 4 == 0;
            let double = transfer & 2 != 0;
            let offset = if opcode == 31 {
                format!("state.r[{rb}]")
            } else {
                format!("{signed:#010x}")
            };
            line!("let address = {base}.wrapping_add({offset});");
            line!(
                "if let Err(exit) = float_transfer(state, bus, address, {rs}, {load}, {double}) {{ return exit; }}"
            );
            if update {
                line!("state.r[{ra}] = address;");
            }
        }
        31 if word & 1 == 0 && matches!(extended, 534 | 662 | 790 | 918 | 983) => {
            let (bytes, swap) = match extended {
                790 | 918 => (2, "|value: u32| u32::from((value as u16).swap_bytes())"),
                983 => (4, "|value: u32| value"),
                _ => (4, "u32::swap_bytes"),
            };
            line!("let address = {base}.wrapping_add(state.r[{rb}]);");
            line!("let swap = {swap};");
            if matches!(extended, 534 | 790) {
                line!("let Some(value) = bus.read(address, {bytes}) else {{");
                line!("    return Exit::Memory {{ pc: state.pc, address, bytes: {bytes} }};");
                line!("}};");
                line!("state.r[{rs}] = swap(value);");
            } else {
                let value = if extended == 983 {
                    format!("state.fpr[{rs}][0] as u32")
                } else {
                    format!("state.r[{rs}]")
                };
                line!("if !bus.write(address, {bytes}, swap({value})) {{");
                line!("    return Exit::Memory {{ pc: state.pc, address, bytes: {bytes} }};");
                line!("}}");
            }
        }
        4 if matches!(extended & 31, 10 | 11) => {
            let copy = (word >> 6) & 31;
            let sum_lane = extended & 1;
            line!("state.paired_sum({rs}, [{ra}, {rb}, {copy}], {sum_lane});");
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        4 | 59 | 63 if matches!(extended, 18 | 20 | 21) => {
            let mode = match opcode {
                4 => "Paired",
                59 => "Single",
                _ => "Double",
            };
            let operation = match extended {
                18 => "Divide",
                20 => "Subtract",
                _ => "Add",
            };
            line!(
                "state.binary_floats({rs}, {ra}, {rb}, FloatFormat::{mode}, FloatOperation::{operation});"
            );
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        4 | 59 | 63
            if rb == 0
                && (extended & 31 == 25 || opcode == 4 && matches!(extended & 31, 12 | 13)) =>
        {
            let rc = (word >> 6) & 31;
            let mode = match (opcode, extended & 31) {
                (4, 12) => "PairedScalar(0)",
                (4, 13) => "PairedScalar(1)",
                (4, _) => "Paired",
                (59, _) => "Single",
                _ => "Double",
            };
            line!(
                "state.binary_floats({rs}, {ra}, {rc}, FloatFormat::{mode}, FloatOperation::Multiply);"
            );
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        4 | 59 | 63
            if matches!(extended & 31, 28..=31)
                || opcode == 4 && matches!(extended & 31, 14 | 15) =>
        {
            let multiplier = (word >> 6) & 31;
            let format = match (opcode, extended & 31) {
                (4, 14) => "PairedScalar(0)",
                (4, 15) => "PairedScalar(1)",
                (4, _) => "Paired",
                (59, _) => "Single",
                _ => "Double",
            };
            let operation = match extended & 31 {
                28 => "Subtract",
                30 => "NegatedSubtract",
                31 => "NegatedAdd",
                _ => "Add",
            };
            line!(
                "state.fused_floats({rs}, [{ra}, {rb}, {multiplier}], FloatFormat::{format}, FusedFloatOperation::{operation});"
            );
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        4 | 63
            if word & 0x0060_0001 == 0
                && (matches!(extended, 0 | 32) || opcode == 4 && matches!(extended, 64 | 96)) =>
        {
            let lane = extended / 64;
            let ordered = extended & 32 != 0;
            let cr_shift = 28 - (rs >> 2) * 4;
            line!(
                "state.compare_floats({cr_shift}, state.fpr[{ra}][{lane}], state.fpr[{rb}][{lane}], {ordered});"
            );
        }
        4 | 59 | 63
            if ra == 0 && matches!((opcode, extended), (4, 24 | 26) | (59, 24) | (63, 26)) =>
        {
            let operation = if extended == 24 {
                "Reciprocal"
            } else {
                "ReciprocalSquareRoot"
            };
            line!(
                "state.float_estimate({rs}, {rb}, {}, FloatEstimate::{operation});",
                opcode == 4
            );
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        63 if ra == 0 && matches!(extended, 14 | 15) => {
            line!("state.float_to_word({rs}, {rb}, {});", extended == 15);
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        63 if ra == 0 && extended == 12 => {
            line!("state.round_to_single({rs}, {rb});");
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        63 if extended == 64 && word & 0x0063_f801 == 0 => {
            let cr_shift = 28 - (rs >> 2) * 4;
            let fpscr_shift = 28 - (ra >> 2) * 4;
            line!("state.take_fpscr_field({cr_shift}, {fpscr_shift});");
        }
        63 if (matches!(extended, 38 | 70 | 583) && word & 0x001f_f800 == 0)
            || (extended == 134 && word & 0x007f_0800 == 0)
            || (extended == 711 && word & 0x0201_0000 == 0) =>
        {
            match extended {
                38 => line!("state.set_fpscr_bit({rs});"),
                70 => line!("state.write_fpscr({:#010x}, 0);", 0x8000_0000u32 >> rs),
                134 => {
                    let shift = 28 - (rs >> 2) * 4;
                    let data = ((word >> 12) & 15) << shift;
                    line!("state.write_fpscr({:#010x}, {data:#010x});", 15u32 << shift);
                }
                583 => {
                    line!("state.fpr[{rs}][0] = 0xfff8_0000_0000_0000 | u64::from(state.fpscr);")
                }
                711 => {
                    let fields = (word >> 17) & 255;
                    let mask = (0..8)
                        .filter(|i| fields & (1 << i) != 0)
                        .fold(0u32, |mask, i| mask | (15 << (i * 4)));
                    line!("state.write_fpscr({mask:#010x}, state.fpr[{rb}][0] as u32);");
                }
                _ => unreachable!(),
            }
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        63 if ra == 0 && matches!(extended, 40 | 72 | 136 | 264) => {
            let bits = format!("state.fpr[{rb}][0]");
            let value = match extended {
                40 => format!("{bits} ^ (1_u64 << 63)"),
                72 => bits,
                136 => format!("{bits} | (1_u64 << 63)"),
                _ => format!("{bits} & !(1_u64 << 63)"),
            };
            line!("state.fpr[{rs}][0] = {value};");
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        4 if (matches!(extended, 40 | 72 | 136 | 264) && ra == 0)
            || matches!(extended, 528 | 560 | 592 | 624) =>
        {
            let pair = match extended {
                40 => format!("state.fpr[{rb}].map(|bits| bits ^ (1_u64 << 63))"),
                72 => format!("state.fpr[{rb}]"),
                136 => format!("state.fpr[{rb}].map(|bits| bits | (1_u64 << 63))"),
                264 => format!("state.fpr[{rb}].map(|bits| bits & !(1_u64 << 63))"),
                _ => {
                    let lanes = (extended - 528) / 32;
                    format!(
                        "[state.fpr[{ra}][{}], state.fpr[{rb}][{}]]",
                        lanes / 2,
                        lanes % 2
                    )
                }
            };
            line!("state.fpr[{rs}] = {pair};");
            if word & 1 != 0 {
                line!("state.record_fpscr();");
            }
        }
        4 | 56 | 57 | 60 | 61
            if opcode != 4 || matches!(extended & 63, 6 | 7 | 38 | 39) && word & 1 == 0 =>
        {
            let indexed = opcode == 4;
            let (update, load, single, gqr, offset) = if indexed {
                (
                    extended & 32 != 0,
                    extended & 1 == 0,
                    word & (1 << 10) != 0,
                    (word >> 7) & 7,
                    format!("state.r[{rb}]"),
                )
            } else {
                let offset = ((word << 20) as i32 >> 20) as u32;
                (
                    opcode & 1 != 0,
                    opcode & 4 == 0,
                    word & (1 << 15) != 0,
                    (word >> 12) & 7,
                    format!("{offset:#010x}"),
                )
            };
            if update && ra == 0 {
                return Err(Error::Unsupported { address, word });
            }
            line!("let address = {base}.wrapping_add({offset});");
            line!(
                "if let Err(exit) = paired_transfer(state, bus, address, {rs}, {gqr}, {single}, {load}) {{ return exit; }}"
            );
            if update {
                line!("state.r[{ra}] = address;");
            }
        }
        16 => {
            let destination = branch_expression(word, 0xfffc, 16);
            if word & 1 != 0 {
                line!("state.lr = state.pc.wrapping_add(4);");
            }
            line!("if branch_taken(state, {rs}, {ra}) {{");
            line!("    state.pc = {destination};");
            line!("    continue;");
            line!("}}");
        }
        18 => {
            let destination = branch_expression(word, 0x03ff_fffc, 26);
            if word & 1 != 0 {
                line!("state.lr = state.pc.wrapping_add(4);");
            }
            // This arm always transfers control. Leave the fall-through
            // assignment out so `rustc -D warnings` can compile the output.
            line!("state.pc = {destination};");
            line!("continue;");
            return Ok(false);
        }
        19 if extended == 0 && word & 0x0063_f801 == 0 => {
            let destination = 28 - (rs >> 2) * 4;
            let source = 28 - (ra >> 2) * 4;
            line!("let field = (state.cr >> {source}) & 15;");
            line!(
                "state.cr = (state.cr & !{:#010x}) | (field << {destination});",
                15u32 << destination
            );
        }
        19 if word & 1 == 0 && matches!(extended, 33 | 129 | 193 | 225 | 257 | 289 | 417 | 449) => {
            let expression = match extended {
                33 => "!(left | right)",
                129 => "left & !right",
                193 => "left ^ right",
                225 => "!(left & right)",
                257 => "left & right",
                289 => "!(left ^ right)",
                417 => "left | !right",
                449 => "left | right",
                _ => unreachable!(),
            };
            let destination = 31 - rs;
            line!("let left = state.cr >> {};", 31 - ra);
            line!("let right = state.cr >> {};", 31 - rb);
            line!("let bit = ({expression}) & 1;");
            line!(
                "state.cr = (state.cr & !{:#010x}) | (bit << {destination});",
                1u32 << destination
            );
        }
        19 if word == 0x4c00_0064 => {
            line!("if let Err(exit) = state.return_from_interrupt(bus) {{ return exit; }}");
            line!("continue;");
            return Ok(false);
        }
        19 if matches!(extended, 16 | 528) && word & 0xe000 == 0 => {
            // A CTR-target branch cannot test or decrement CTR. With LK the
            // destination comes from the old register, before LR is replaced.
            if extended == 528 && rs & 4 == 0 {
                return Err(Error::Unsupported { address, word });
            }
            let target = if extended == 16 { "lr" } else { "ctr" };
            line!("let destination = state.{target} & !3;");
            if word & 1 != 0 {
                line!("state.lr = state.pc.wrapping_add(4);");
            }
            if rs & 20 == 20 {
                line!("state.pc = destination;");
                line!("continue;");
                return Ok(false);
            }
            line!("if branch_taken(state, {rs}, {ra}) {{");
            line!("    state.pc = destination;");
            line!("    continue;");
            line!("}}");
        }
        _ => return Err(Error::Unsupported { address, word }),
    }
    Ok(true)
}

fn branch_target(address: u32, word: u32, mask: u32, bits: u32) -> u32 {
    let displacement = branch_displacement(word, mask, bits);
    if word & 2 != 0 {
        displacement
    } else {
        address.wrapping_add(displacement)
    }
}

fn branch_expression(word: u32, mask: u32, bits: u32) -> String {
    let displacement = branch_displacement(word, mask, bits);
    if word & 2 != 0 {
        format!("{displacement:#010x}")
    } else {
        format!("state.pc.wrapping_add({displacement:#010x})")
    }
}

fn branch_displacement(word: u32, mask: u32, bits: u32) -> u32 {
    let shift = 32 - bits;
    ((((word & mask) << shift) as i32) >> shift) as u32
}

fn emit_compare(source: &mut String, field: u32, lhs: &str, rhs: &str) {
    let shift = (7 - field) * 4;
    writeln!(
        source,
        "                let rhs = {rhs};\n\
                    let comparison = match ({lhs}).cmp(&rhs) {{\n\
                        std::cmp::Ordering::Less => 8u32,\n\
                        std::cmp::Ordering::Greater => 4u32,\n\
                        std::cmp::Ordering::Equal => 2u32,\n\
                    }} | u32::from(state.summary_overflow);\n\
                    state.cr = (state.cr & !{:#010x}) | (comparison << {shift});",
        15u32 << shift
    )
    .unwrap();
}
