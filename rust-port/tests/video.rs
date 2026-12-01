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
