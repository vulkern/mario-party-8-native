// SPDX-License-Identifier: GPL-3.0-or-later
//! Wii video timing shared by the Rust machine and the existing host.

const TIME_BASE_HZ: f64 = crate::TIME_BASE_HZ as f64;
const SAMPLES_PER_SECOND: f64 = 13_500_000.0;
const INTERRUPT_ENABLE: u32 = 0x1000_0000;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Timing {
    half_line_ticks: f64,
    odd_half_lines: u32,
    frame_half_lines: u32,
    half_line_width: u32,
}

#[derive(Clone, Copy, Default, Debug)]
#[repr(C)]
pub struct Beam {
    origin: u64,
    done_through: u64,
}

impl Timing {
    pub fn from_registers(vertical: u32, horizontal: u32, odd: u32, even: u32, clock: u32) -> Self {
        let equalize = vertical & 0xf;
        let active = (vertical >> 4) & 0x3ff;
        let field_lines = |blanking| {
            3 * equalize + (blanking & 0x3ff_u32) + 2 * active + ((blanking >> 16) & 0x3ff_u32)
        };
        let mut width = horizontal & 0x1ff;
        let mut odd_lines = field_lines(odd);
        let mut even_lines = field_lines(even);
        let mut samples = SAMPLES_PER_SECOND * f64::from(1 + (clock & 1));
        if width == 0 || odd_lines == 0 || even_lines == 0 {
            (width, odd_lines, even_lines, samples) = (429, 525, 525, SAMPLES_PER_SECOND);
        }
        let mut ticks = TIME_BASE_HZ / samples * f64::from(width);
        let rate = TIME_BASE_HZ / (ticks * f64::from(odd_lines));
        if rate > 59.0 && rate < 61.0 {
            ticks = TIME_BASE_HZ / 60.0 / f64::from(odd_lines);
        }
        Self {
            half_line_ticks: ticks,
            odd_half_lines: odd_lines,
            frame_half_lines: odd_lines + even_lines,
            half_line_width: width,
        }
    }

    pub fn field_rate(self) -> f64 {
        TIME_BASE_HZ / (self.half_line_ticks * f64::from(self.odd_half_lines))
    }

    fn interrupt_position(self, value: u32) -> Option<u64> {
        // VI compares the programmed 11-bit VCT to the one-based beam
        // position. Off-screen values never alias back into the frame.
        let line = ((value >> 16) & 0x7ff).checked_sub(1)?;
        let horizontal = value & 0x7ff;
        let half_line = line * 2 + u32::from(horizontal > self.half_line_width);
        (half_line < self.frame_half_lines).then_some(u64::from(half_line))
    }
}

impl Beam {
    pub(crate) fn from_tick(tick: u64) -> Self {
        Self {
            origin: tick.max(1),
            done_through: 0,
        }
    }

    /// Bit 0 marks a retrace; bits 1–4 mark enabled display interrupts 0–3.
    pub fn advance(&mut self, timing: Timing, now: u64, interrupts: [u32; 4]) -> u32 {
        self.advance_comparators(
            timing,
            now,
            interrupts.map(|word| {
                if word & INTERRUPT_ENABLE != 0 {
                    word
                } else {
                    0
                }
            }),
        )
    }

    /// Bit 0 marks a retrace; bits 1–4 mark all comparator matches, even masked ones.
    pub(crate) fn advance_comparators(
        &mut self,
        timing: Timing,
        now: u64,
        interrupts: [u32; 4],
    ) -> u32 {
        if self.origin == 0 || now < self.origin {
            self.origin = now;
        }
        let passed = ((now - self.origin) as f64 / timing.half_line_ticks) as u64 + 1;
        if passed <= self.done_through {
            return 0;
        }
        let frame = u64::from(timing.frame_half_lines);
        let from = self.done_through.max(passed.saturating_sub(frame));
        self.done_through = passed;
        let comes = |at| from + (at + frame - from % frame) % frame < passed;
        let mut events = u32::from(comes(0) || comes(u64::from(timing.odd_half_lines)));
        for (index, value) in interrupts.into_iter().enumerate() {
            if timing.interrupt_position(value).is_some_and(comes) {
                events |= 1 << (index + 1);
            }
        }
        let frames = (passed - 1) / frame;
        if frames > 1 {
            let moved = (frames - 1) * frame;
            self.origin += (moved as f64 * timing.half_line_ticks) as u64;
            self.done_through -= moved;
        }
        events
    }

    pub fn next_due(&self, timing: Timing, now: u64, interrupts: [u32; 4]) -> u64 {
        if self.origin == 0 {
            return now;
        }
        let frame = u64::from(timing.frame_half_lines);
        let targets = [0, u64::from(timing.odd_half_lines)].into_iter().chain(
            interrupts
                .into_iter()
                .filter(|value| value & INTERRUPT_ENABLE != 0)
                .filter_map(|value| timing.interrupt_position(value)),
        );
        let distance = targets
            .map(|at| (at + frame - self.done_through % frame) % frame)
            .min()
            .unwrap_or(frame);
        let next = self.done_through + distance;
        self.origin + (next as f64 * timing.half_line_ticks) as u64 + 1
    }

    pub fn position(&self, timing: Timing, now: u64) -> (u32, u32) {
        let origin = if self.origin == 0 {
            now
        } else {
            self.origin.min(now)
        };
        let into = (now - origin) as f64 / timing.half_line_ticks;
        let whole = into as u64;
        let half_line = (whole % u64::from(timing.frame_half_lines)) as u32;
        let vertical = half_line / 2 + 1;
        let horizontal = ((into - whole as f64 + f64::from(half_line & 1))
            * f64::from(timing.half_line_width)) as u32
            + 1;
        (vertical, horizontal)
    }
}

// The C host owns all state. Timing and the four registers are passed by value.
#[unsafe(no_mangle)]
extern "C" fn wii_vi_timing(
    vertical: u32,
    horizontal: u32,
    odd: u32,
    even: u32,
    clock: u32,
) -> Timing {
    Timing::from_registers(vertical, horizontal, odd, even, clock)
}

#[repr(C)]
struct Interrupts {
    word: [u32; 4],
}

#[unsafe(no_mangle)]
extern "C" fn wii_vi_advance(
    beam: &mut Beam,
    timing: Timing,
    now: u64,
    interrupts: Interrupts,
) -> u32 {
    beam.advance(timing, now, interrupts.word)
}

#[unsafe(no_mangle)]
extern "C" fn wii_vi_next_due(
    beam: &Beam,
    timing: Timing,
    now: u64,
    interrupts: Interrupts,
) -> u64 {
    beam.next_due(timing, now, interrupts.word)
}

#[unsafe(no_mangle)]
extern "C" fn wii_vi_position(beam: &Beam, timing: Timing, now: u64, vertical: i32) -> u32 {
    let (line, sample) = beam.position(timing, now);
    if vertical != 0 { line } else { sample }
}
