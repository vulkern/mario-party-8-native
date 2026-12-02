// SPDX-License-Identifier: GPL-3.0-or-later
//! Submission timing for a PC presenter, independent of Wii video and game time.

use std::{fmt, time::Duration};

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The maximum requested cadence of host frame submissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentationLimit(Option<u16>);

impl PresentationLimit {
    pub const UNCAPPED: Self = Self(None);

    pub fn fixed(fps: u16) -> Result<Self, InvalidFrameRate> {
        if (30..=240).contains(&fps) {
            Ok(Self(Some(fps)))
        } else {
            Err(InvalidFrameRate(fps))
        }
    }

    pub const fn fps(self) -> Option<u16> {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidFrameRate(pub u16);

impl fmt::Display for InvalidFrameRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "presentation limit {} is outside 30–240 FPS", self.0)
    }
}

impl std::error::Error for InvalidFrameRate {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockRegression {
    pub previous: Duration,
    pub supplied: Duration,
}

impl fmt::Display for ClockRegression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "presentation elapsed time moved backwards from {:?} to {:?}",
            self.previous, self.supplied
        )
    }
}

impl std::error::Error for ClockRegression {}

/// Controls when the host may submit the next image. The caller owns the clock,
/// event loop, device calls, and any distinction between new and repeated images.
pub struct PresentationPacer {
    limit: PresentationLimit,
    last_elapsed: Duration,
    last_granted: Option<Duration>,
    // The deadline in units of elapsed nanoseconds multiplied by the current
    // frame rate. Each period advances by 1e9 of these units exactly.
    deadline_scaled: u128,
}

impl PresentationPacer {
    /// The first submission is due immediately at `elapsed`.
    pub fn new(limit: PresentationLimit, elapsed: Duration) -> Self {
        Self {
            limit,
            last_elapsed: elapsed,
            last_granted: None,
            deadline_scaled: elapsed.as_nanos() * u128::from(limit.fps().unwrap_or(0)),
        }
    }

    /// Change the cap using the last granted submission as the new reference.
    /// With no previous submission the first one is immediately due. Setting
    /// the existing limit again preserves its fractional timing.
    pub fn set_limit(
        &mut self,
        limit: PresentationLimit,
        elapsed: Duration,
    ) -> Result<(), ClockRegression> {
        self.observe(elapsed)?;
        if limit == self.limit {
            return Ok(());
        }
        self.limit = limit;
        if let Some(fps) = limit.fps() {
            let reference = self.last_granted.unwrap_or(elapsed).as_nanos();
            self.deadline_scaled = reference * u128::from(fps);
            if self.last_granted.is_some() {
                self.deadline_scaled += NANOS_PER_SECOND;
            }
        }
        Ok(())
    }

    /// Earliest deadline rounded up to a whole nanosecond. A deadline may
    /// already be due. Returns `None` when uncapped or beyond `Duration::MAX`.
    pub fn next_deadline(&self) -> Option<Duration> {
        let fps = u128::from(self.limit.fps()?);
        let nanos = self.deadline_scaled.div_ceil(fps);
        let secs = u64::try_from(nanos / NANOS_PER_SECOND).ok()?;
        Some(Duration::new(secs, (nanos % NANOS_PER_SECOND) as u32))
    }

    /// Consume one submission opportunity when due. A late caller gets one
    /// opportunity and the next period starts from the actual time, preventing
    /// a burst of submissions after a missed deadline.
    pub fn try_acquire(&mut self, elapsed: Duration) -> Result<bool, ClockRegression> {
        self.observe(elapsed)?;
        if let Some(fps) = self.limit.fps() {
            let fps = u128::from(fps);
            let now = elapsed.as_nanos() * fps;
            if now < self.deadline_scaled {
                return Ok(false);
            }
            // Being on the first eligible integer nanosecond can leave a
            // fractional remainder of less than one nanosecond.
            if now - self.deadline_scaled >= fps {
                self.deadline_scaled = now;
            }
            self.deadline_scaled += NANOS_PER_SECOND;
        }
        self.last_granted = Some(elapsed);
        Ok(true)
    }

    fn observe(&mut self, elapsed: Duration) -> Result<(), ClockRegression> {
        if elapsed < self.last_elapsed {
            return Err(ClockRegression {
                previous: self.last_elapsed,
                supplied: elapsed,
            });
        }
        self.last_elapsed = elapsed;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_every_whole_rate_in_range_and_uncapped_mode() {
        for fps in 30..=240 {
            assert_eq!(PresentationLimit::fixed(fps).unwrap().fps(), Some(fps));
        }
        for fps in [0, 1, 29, 241, u16::MAX] {
            assert_eq!(PresentationLimit::fixed(fps), Err(InvalidFrameRate(fps)));
        }
        let elapsed = Duration::from_secs(2);
        let mut pacer = PresentationPacer::new(PresentationLimit::UNCAPPED, elapsed);
        assert_eq!(pacer.next_deadline(), None);
        assert!(pacer.try_acquire(elapsed).unwrap());
        assert!(pacer.try_acquire(elapsed).unwrap());
    }

    #[test]
    fn nanosecond_rounding_does_not_drift_from_the_exact_rate() {
        let anchor = Duration::from_millis(171);
        for fps in [30_u16, 50, 59, 60, 75, 120, 144, 165, 239, 240] {
            let mut pacer = PresentationPacer::new(PresentationLimit::fixed(fps).unwrap(), anchor);
            assert_eq!(pacer.next_deadline(), Some(anchor));
            assert!(pacer.try_acquire(anchor).unwrap());
            for slot in 1..=20 * u64::from(fps) {
                let nanos = (slot * 1_000_000_000).div_ceil(u64::from(fps));
                let due = anchor + Duration::from_nanos(nanos);
                assert_eq!(pacer.next_deadline(), Some(due));
                assert!(!pacer.try_acquire(due - Duration::from_nanos(1)).unwrap());
                assert!(pacer.try_acquire(due).unwrap());
                assert!(!pacer.try_acquire(due).unwrap());
            }
        }
    }

    #[test]
    fn late_frames_do_not_resume_in_a_burst() {
        let cap = PresentationLimit::fixed(60).unwrap();
        let mut pacer = PresentationPacer::new(cap, Duration::ZERO);
        assert!(pacer.try_acquire(Duration::ZERO).unwrap());
        let late = Duration::from_nanos(49_999_999);
        assert!(pacer.try_acquire(late).unwrap());
        assert!(!pacer.try_acquire(late).unwrap());
        assert!(!pacer.try_acquire(Duration::from_millis(50)).unwrap());
        assert_eq!(
            pacer.next_deadline(),
            Some(late + Duration::from_nanos(16_666_667))
        );

        let resume = Duration::from_secs(120);
        assert!(pacer.try_acquire(resume).unwrap());
        assert!(
            !pacer
                .try_acquire(resume + Duration::from_millis(1))
                .unwrap()
        );
        assert!(
            pacer
                .try_acquire(resume + Duration::from_nanos(16_666_667))
                .unwrap()
        );
    }

    #[test]
    fn rate_changes_reference_the_last_grant_and_reject_a_backwards_clock() {
        let cap60 = PresentationLimit::fixed(60).unwrap();
        let cap120 = PresentationLimit::fixed(120).unwrap();
        let mut pacer = PresentationPacer::new(cap60, Duration::ZERO);
        assert!(pacer.try_acquire(Duration::ZERO).unwrap());
        let changed = Duration::from_millis(6);
        pacer.set_limit(cap120, changed).unwrap();
        assert!(!pacer.try_acquire(changed).unwrap());
        let due = Duration::from_nanos(8_333_334);
        assert_eq!(pacer.next_deadline(), Some(due));
        assert!(pacer.try_acquire(due).unwrap());
        assert_eq!(
            pacer.next_deadline(),
            Some(Duration::from_nanos(16_666_667))
        );

        let later = Duration::from_millis(10);
        pacer.set_limit(cap120, later).unwrap();
        assert_eq!(
            pacer.next_deadline(),
            Some(Duration::from_nanos(16_666_667))
        );
        assert_eq!(
            pacer.set_limit(cap60, changed),
            Err(ClockRegression {
                previous: later,
                supplied: changed
            })
        );
        assert_eq!(
            pacer.try_acquire(changed),
            Err(ClockRegression {
                previous: later,
                supplied: changed
            })
        );
        assert_eq!(
            pacer.next_deadline(),
            Some(Duration::from_nanos(16_666_667))
        );

        pacer.set_limit(PresentationLimit::UNCAPPED, later).unwrap();
        assert!(pacer.try_acquire(later).unwrap());
        pacer.set_limit(cap60, later).unwrap();
        assert!(!pacer.try_acquire(later).unwrap());
        assert_eq!(
            pacer.next_deadline(),
            Some(later + Duration::from_nanos(16_666_667))
        );
    }

    #[test]
    fn deadline_past_duration_max_does_not_grant_repeated_frames() {
        let cap = PresentationLimit::fixed(240).unwrap();
        let mut pacer = PresentationPacer::new(cap, Duration::MAX);
        assert_eq!(pacer.next_deadline(), Some(Duration::MAX));
        assert!(pacer.try_acquire(Duration::MAX).unwrap());
        assert_eq!(pacer.next_deadline(), None);
        assert!(!pacer.try_acquire(Duration::MAX).unwrap());
    }
}
