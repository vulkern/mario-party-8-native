use mp8_disc::video::{Beam, Timing};

const START: u64 = 10_000_000;
const PAL_FIELD: u64 = 1_215_000;

fn pal_timing() -> Timing {
    Timing::from_registers(0, 432, 625, 625, 0)
}

#[test]
fn field_rates_follow_pal_clock_and_ntsc_fallback() {
    assert_eq!(pal_timing().field_rate(), 50.0);
    assert_eq!(Timing::from_registers(0, 0, 0, 0, 0).field_rate(), 60.0);
    assert_eq!(
        Timing::from_registers(0, 432, 625, 625, 1).field_rate(),
        100.0
    );
}

#[test]
fn advances_retraces_and_only_enabled_interrupts() {
    let timing = pal_timing();
    let mut beam = Beam::default();
    let registers = [0x1001_0000, 0x1001_01b1, 0x0001_01b1, 0];
    assert_eq!(beam.next_due(timing, START, registers), START);
    assert_eq!(beam.position(timing, START), (1, 1));
    assert_eq!(beam.advance(timing, START, registers), 0b0011);
    assert_eq!(beam.advance(timing, START, registers), 0);
    assert_eq!(beam.next_due(timing, START, registers), START + 1_945);
    assert_eq!(beam.advance(timing, START + 1_944, registers), 0b0100);
    assert_eq!(beam.position(timing, START + 1_944), (1, 433));
    assert_eq!(
        beam.next_due(timing, START + 1_944, registers),
        START + PAL_FIELD + 1
    );
}

#[test]
fn ignores_zero_and_out_of_frame_compare_lines_without_wrapping() {
    let timing = pal_timing();
    let mut beam = Beam::default();
    let registers = [
        0x1000_0001, // VCT 0 is never reached by the one-based beam.
        0x1272_0001, // VCT 626 is one line beyond PAL's total.
        0x1401_0001, // VCT 1025 must not alias to line 1.
        0x1271_01b1, // Last valid PAL half-line (VCT 625, HCT 433).
    ];
    assert_eq!(beam.advance(timing, START, registers), 1);
    assert_eq!(
        beam.next_due(timing, START, registers),
        START + PAL_FIELD + 1
    );
    let last = START + 1_249 * 1_944;
    assert_eq!(beam.advance(timing, last - 1, registers), 1);
    assert_eq!(beam.advance(timing, last, registers), 0b1_0000);
    assert_eq!(beam.advance(timing, START + 2 * PAL_FIELD, registers), 1);
}

#[test]
fn catches_up_after_a_pause_without_repeating_events() {
    let timing = pal_timing();
    let mut beam = Beam::default();
    let registers = [0, 0, 0, 0];
    assert_eq!(beam.advance(timing, START, registers), 1);
    let later = START + 701 * PAL_FIELD;
    assert_eq!(beam.advance(timing, later, registers), 1);
    assert_eq!(beam.advance(timing, later, registers), 0);
    assert_eq!(
        beam.next_due(timing, later, registers),
        later + PAL_FIELD + 1
    );
    assert_eq!(beam.position(timing, later), (313, 433));
}
