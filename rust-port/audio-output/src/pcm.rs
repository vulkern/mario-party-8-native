// SPDX-License-Identifier: GPL-3.0-or-later

use std::num::{NonZeroU16, NonZeroU32};

use rtrb::{Consumer, Producer, RingBuffer};

use crate::UnsupportedSampleRate;

#[derive(Clone, Copy)]
struct Frame {
    samples: [i16; 2],
    sample_rate_hz: u32,
}

pub(super) struct PcmInput(Producer<Frame>);

pub(super) struct PcmRenderer {
    queue: Consumer<Frame>,
    output_rate_hz: u64,
    phase: u64,
    current: Option<Frame>,
    following: Option<Frame>,
}

pub(super) fn pcm_queue(capacity: usize, output_rate_hz: NonZeroU32) -> (PcmInput, PcmRenderer) {
    let (producer, queue) = RingBuffer::new(capacity);
    let renderer = PcmRenderer {
        queue,
        output_rate_hz: u64::from(output_rate_hz.get()),
        phase: 0,
        current: None,
        following: None,
    };
    (PcmInput(producer), renderer)
}

impl PcmInput {
    pub(super) fn submit(
        &mut self,
        sample_rate_hz: u32,
        frames: &[[i16; 2]],
    ) -> Result<usize, UnsupportedSampleRate> {
        if !matches!(sample_rate_hz, 32_000 | 48_000) {
            return Err(UnsupportedSampleRate(sample_rate_hz));
        }
        // The producer never waits for the callback. The caller can drop the
        // unaccepted suffix or submit it again after the queue has drained.
        for (index, &samples) in frames.iter().enumerate() {
            if self
                .0
                .push(Frame {
                    samples,
                    sample_rate_hz,
                })
                .is_err()
            {
                return Ok(index);
            }
        }
        Ok(frames.len())
    }
}

impl PcmRenderer {
    fn next_frame(&mut self) -> [f32; 2] {
        let Some(mut current) = self.current.or_else(|| self.queue.pop().ok()) else {
            return [0.0; 2];
        };
        while self.phase >= self.output_rate_hz {
            let Some(next) = self.following.take().or_else(|| self.queue.pop().ok()) else {
                self.current = None;
                self.phase = 0;
                return [0.0; 2];
            };
            self.phase -= self.output_rate_hz;
            if next.sample_rate_hz != current.sample_rate_hz {
                self.phase = 0;
            }
            current = next;
        }
        self.current = Some(current);

        let mut samples = current.samples.map(f32::from);
        if self.phase != 0 {
            if self.following.is_none() {
                self.following = self.queue.pop().ok();
            }
            // Interpolate within a rate segment. At its boundary or at an
            // underrun, hold this value only until the next input frame is due.
            if let Some(next) = self.following
                && next.sample_rate_hz == current.sample_rate_hz
            {
                let fraction = self.phase as f32 / self.output_rate_hz as f32;
                for (sample, next) in samples.iter_mut().zip(next.samples) {
                    *sample += (f32::from(next) - *sample) * fraction;
                }
            }
        }
        self.phase += u64::from(current.sample_rate_hz);
        samples.map(|value| value / 32_768.0)
    }

    pub(super) fn render<T: Copy>(
        &mut self,
        output: &mut [T],
        channels: NonZeroU16,
        convert: impl Fn(f32) -> T,
    ) {
        let mut frames = output.chunks_exact_mut(usize::from(channels.get()));
        for frame in &mut frames {
            let [left, right] = self.next_frame();
            match frame {
                [only] => *only = convert((left + right) * 0.5),
                [front_left, front_right, others @ ..] => {
                    *front_left = convert(left);
                    *front_right = convert(right);
                    others.fill(convert(0.0));
                }
                [] => unreachable!("channel count is non-zero"),
            }
        }
        frames.into_remainder().fill(convert(0.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(capacity: usize, rate: u32) -> (PcmInput, PcmRenderer) {
        pcm_queue(capacity, NonZeroU32::new(rate).unwrap())
    }

    #[test]
    fn queues_only_a_bounded_prefix_and_keeps_signed_stereo_order() {
        let (mut input, mut renderer) = queue(2, 48_000);
        assert_eq!(
            input.submit(44_100, &[[1, 2]]),
            Err(UnsupportedSampleRate(44_100))
        );
        assert_eq!(
            input.submit(48_000, &[[i16::MIN, 0x4000], [0x2000, -0x1000], [1, 2]]),
            Ok(2)
        );
        assert_eq!(input.submit(48_000, &[[3, 4]]), Ok(0));

        let mut output = [1.0; 13];
        renderer.render(&mut output, NonZeroU16::new(4).unwrap(), |sample| sample);
        assert_eq!(
            output,
            [
                -1.0, 0.5, 0.0, 0.0, 0.25, -0.125, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            ]
        );
        assert_eq!(input.submit(48_000, &[[0x4000, 0]]), Ok(1));
        let mut mono = [0.0; 2];
        renderer.render(&mut mono, NonZeroU16::MIN, |sample| sample);
        assert_eq!(mono, [0.25, 0.0]);
    }

    #[test]
    fn interpolates_32_khz_and_resumes_from_an_underrun_without_a_stale_frame() {
        let (mut input, mut renderer) = queue(8, 48_000);
        assert_eq!(
            input.submit(
                32_000,
                &[[0, 0], [3000, -3000], [6000, -6000], [9000, -9000]]
            ),
            Ok(4)
        );
        for expected in [0., 2000., 4000., 6000., 8000., 9000., 0., 0.] {
            let [left, right] = renderer.next_frame();
            assert!((left * 32_768.0 - expected).abs() < 0.001);
            assert!((right * 32_768.0 + expected).abs() < 0.001);
        }
        assert_eq!(input.submit(32_000, &[[0x4000, -0x4000]]), Ok(1));
        assert_eq!(renderer.next_frame(), [0.5, -0.5]);
    }

    #[test]
    fn keeps_guest_rate_segments_separate_and_supports_slower_endpoints() {
        let (mut input, mut renderer) = queue(8, 48_000);
        assert_eq!(input.submit(32_000, &[[1200; 2], [2400; 2]]), Ok(2));
        assert_eq!(input.submit(48_000, &[[10_000; 2], [12_000; 2]]), Ok(2));
        for expected in [1200., 2000., 2400., 10_000., 12_000., 0.] {
            assert!((renderer.next_frame()[0] * 32_768.0 - expected).abs() < 0.001);
        }

        let (mut input, mut renderer) = queue(8, 32_000);
        let frames = std::array::from_fn::<_, 7, _>(|i| [i as i16 * 1000; 2]);
        assert_eq!(input.submit(48_000, &frames), Ok(frames.len()));
        for expected in [0., 1500., 3000., 4500., 6000., 0.] {
            assert!((renderer.next_frame()[0] * 32_768.0 - expected).abs() < 0.001);
        }
    }
}
