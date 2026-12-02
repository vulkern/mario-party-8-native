// SPDX-License-Identifier: GPL-3.0-or-later

use std::{thread, time::Duration};

use mp8_disc::machine::{BootMachine, DspInterrupt};

const AI_CONTROL: u32 = 0xcd00_6c00;
const DSP_CONTROL: u32 = 0xcc00_500a;
const DMA_START: u32 = 0xcc00_5030;
const DMA_CONTROL: u32 = 0xcc00_5036;
const PI_MASK: u32 = 0xcc00_3004;
const PI_DSP: u32 = 1 << 6;
const AUDIO_DMA_FLAG: u32 = DspInterrupt::AudioDma as u32;
const DSP_AUDIO_INTERRUPT_ENABLED: u32 = 0x0804 | (AUDIO_DMA_FLAG << 1);
const MAX_BUFFERED_BLOCKS: usize = 512;
const SOURCE: u32 = 0x1000_2000;
const STEREO: [[i16; 2]; 8] = [
    [i16::MIN, i16::MAX],
    [0x1234, -0x2345],
    [-0x3456, 0x4567],
    [0, -1],
    [1, 0],
    [-2, 0x4000],
    [0x1080, -0x1020],
    [-1, 1],
];

fn drain_and_check(machine: &mut BootMachine, sample_rate_hz: u32) {
    let mut blocks = 0;
    for _ in 0..MAX_BUFFERED_BLOCKS {
        let Some(block) = machine.take_buffered_audio_pcm() else {
            break;
        };
        assert_eq!(block.sample_rate_hz, sample_rate_hz);
        assert_eq!(block.frames, STEREO);
        blocks += 1;
    }
    assert!(blocks > 0, "the guest DMA supplied no PCM");
    assert_eq!(machine.take_buffered_audio_pcm(), None);
}

fn observe_irq(sample_rate_hz: u32, consume_before_ack: bool) -> [Option<u32>; 4] {
    let mut machine = BootMachine::default();
    for (index, [left, right]) in STEREO.into_iter().enumerate() {
        let address = (SOURCE | 0x8000_0000) + index as u32 * 4;
        let [right_hi, right_lo] = right.to_be_bytes();
        let [left_hi, left_lo] = left.to_be_bytes();
        let word = u32::from_be_bytes([right_hi, right_lo, left_hi, left_lo]);
        assert!(machine.write(address, 4, word));
    }
    let ai_rate = if sample_rate_hz == 32_000 { 1 << 6 } else { 0 };
    assert!(machine.write(AI_CONTROL, 4, ai_rate));
    assert!(machine.write(DSP_CONTROL, 2, DSP_AUDIO_INTERRUPT_ENABLED));
    assert!(machine.write(PI_MASK, 4, PI_DSP));
    assert!(machine.write(DMA_START, 4, SOURCE));
    let initial = machine.pending_interrupt_vector();
    assert!(machine.write(DMA_CONTROL, 2, 0x8001));

    // BootMachine reads a real monotonic clock. Wait several periods, then
    // check only sample content and latched flags. A one-block circular DMA
    // keeps them independent of the exact sleep duration.
    thread::sleep(Duration::from_millis(2));
    if consume_before_ack {
        assert_eq!(machine.take_buffered_audio_pcm(), None);
    }
    let pending = machine.pending_interrupt_vector();
    // Stop future reloads before testing whether draining changes the IRQ.
    assert!(machine.write(DMA_CONTROL, 2, 0));
    if consume_before_ack {
        drain_and_check(&mut machine, sample_rate_hz);
    }
    let before_ack = machine.pending_interrupt_vector();
    assert!(machine.write(DSP_CONTROL, 2, DSP_AUDIO_INTERRUPT_ENABLED | AUDIO_DMA_FLAG));
    let after_ack = machine.pending_interrupt_vector();
    if !consume_before_ack {
        drain_and_check(&mut machine, sample_rate_hz);
    }
    [initial, pending, before_ack, after_ack]
}

#[test]
fn mmio_dma_supplies_signed_stereo_at_both_rates_without_consuming_guest_irq() {
    for sample_rate_hz in [32_000, 48_000] {
        let expected = [None, Some(0x500), Some(0x500), None];
        let with_consumer = observe_irq(sample_rate_hz, true);
        let without_consumer = observe_irq(sample_rate_hz, false);
        assert_eq!(with_consumer, expected);
        assert_eq!(with_consumer, without_consumer);
    }
}
