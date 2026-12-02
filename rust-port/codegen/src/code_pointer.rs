//! Discover text addresses loaded as constants, including callbacks.

use mp8_disc::loader::Dol;

pub(crate) fn target(dol: &Dol<'_>, address: u32, high: u32) -> Option<u32> {
    let register = (high >> 21) & 31;
    if high & 0x001f_0000 != 0 || register == 0 {
        return None;
    }

    // On this CPU a signed low half uses the adjusted upper half. The
    // unsigned form combines the halves with OR. Stop on register changes
    // and instructions whose control flow or writes are not classified here.
    for distance in 1..=16 {
        let next = address.checked_add(distance * 4)?;
        let bytes = dol.text_range(next, 4).ok()?;
        let word = u32::from_be_bytes(bytes.try_into().unwrap());
        let rt = (word >> 21) & 31;
        let ra = (word >> 16) & 31;
        let opcode = word >> 26;
        if rt == register && ra == register && matches!(opcode, 14 | 24) {
            let upper = high << 16;
            let target = if opcode == 14 {
                upper.wrapping_add(word as i16 as i32 as u32)
            } else {
                upper | u32::from(word as u16)
            };
            return dol.text_range(target, 4).ok().map(|_| target);
        }
        match opcode {
            7 | 8 | 12..=15 | 32 | 34 | 40 | 42 if rt != register => {}
            20 | 21 | 23..=29 if ra != register => {}
            // mulhwu, mulhw, add, addo
            31 if matches!((word >> 1) & 0x3ff, 11 | 75 | 266 | 778) && rt != register => {}
            31 if (word >> 1) & 0x3ff == 444 && ra != register => {} // or, including mr
            10 | 11 | 36 | 38 | 44 | 47 | 48 | 50 | 52 | 54 => {}
            _ => break,
        }
    }
    None
}
