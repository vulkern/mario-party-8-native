//! Discover text addresses loaded as constants, including callbacks.

use mp8_disc::loader::Dol;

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
            } else if dol.data_range(target, 12).is_ok()
                && stored_as_object_table(dol, next, destination)
                && let Some(methods) = virtual_methods(dol, target)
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

fn preserves_register(word: u32, register: u32) -> bool {
    let rt = (word >> 21) & 31;
    let ra = (word >> 16) & 31;
    match word >> 26 {
        7 | 8 | 12..=15 | 32 | 34 | 40 | 42 => rt != register,
        20 | 21 | 23..=29 => ra != register,
        31 => match (word >> 1) & 0x3ff {
            11 | 75 | 266 | 778 => rt != register, // mulhwu, mulhw, add, addo
            444 => ra != register,                 // or, including mr
            _ => false,
        },
        10 | 11 | 36 | 38 | 44 | 47 | 48 | 50 | 52 | 54 => true,
        _ => false,
    }
}

fn stored_as_object_table(dol: &Dol<'_>, materialized: u32, register: u32) -> bool {
    for offset in (4..=32).step_by(4) {
        let Some(word) = materialized
            .checked_add(offset)
            .and_then(|pc| text_word(dol, pc))
        else {
            break;
        };
        let rt = (word >> 21) & 31;
        let ra = (word >> 16) & 31;
        if word >> 26 == 36 && rt == register && ra != 0 && ra != register && word as u16 == 0 {
            return true;
        }
        if !preserves_register(word, register) {
            break;
        }
    }
    false
}

fn virtual_methods(dol: &Dol<'_>, address: u32) -> Option<Vec<u32>> {
    // Look for a zero offset-to-top and null RTTI, then a bounded run of
    // aligned text pointers. The initialized table must end in a null word.
    if address & 3 != 0 || dol.data_range(address, 8).ok()? != [0; 8] {
        return None;
    }
    let mut methods = Vec::new();
    for index in 0..=128 {
        let offset = 8 + 4 * index;
        let prefix = dol.data_range(address, offset + 4).ok()?;
        let pointer = u32::from_be_bytes(prefix[offset..].try_into().ok()?);
        if pointer == 0 {
            return (methods.len() >= 2).then_some(methods);
        }
        dol.text_range(pointer, 4).ok()?;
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
}
