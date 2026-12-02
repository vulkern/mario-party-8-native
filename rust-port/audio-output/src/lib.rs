// SPDX-License-Identifier: GPL-3.0-or-later
//! Playback for host-endian, signed stereo PCM from Wii audio DMA.

#[cfg(any(windows, test))]
mod pcm;

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::{AudioOutput, OpenError};

/// A guest sample rate outside the Wii DMA rates of 32,000 and 48,000 Hz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedSampleRate(pub u32);

impl std::fmt::Display for UnsupportedSampleRate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsupported Wii DMA sample rate of {} Hz", self.0)
    }
}

impl std::error::Error for UnsupportedSampleRate {}
