// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    fmt,
    num::{NonZeroU16, NonZeroU32},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use cpal::{
    FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::{
    UnsupportedSampleRate,
    pcm::{PcmInput, PcmRenderer, pcm_queue},
};

const QUEUE_FRAMES: usize = 4_096;

#[derive(Debug)]
pub enum OpenError {
    NoDefaultEndpoint,
    InvalidEndpointConfig,
    UnsupportedEndpointFormat(SampleFormat),
    Backend(cpal::Error),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDefaultEndpoint => f.write_str("Windows has no default audio output endpoint"),
            Self::InvalidEndpointConfig => {
                f.write_str("default audio endpoint returned an invalid configuration")
            }
            Self::UnsupportedEndpointFormat(format) => write!(
                f,
                "unsupported default audio endpoint sample format {format}"
            ),
            Self::Backend(error) => write!(f, "could not open Windows audio output: {error}"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error),
            _ => None,
        }
    }
}

impl From<cpal::Error> for OpenError {
    fn from(error: cpal::Error) -> Self {
        Self::Backend(error)
    }
}

/// Plays Wii DMA frames through the Windows default WASAPI output endpoint.
pub struct AudioOutput {
    _stream: Stream,
    input: PcmInput,
    stream_failed: Arc<AtomicBool>,
}

impl AudioOutput {
    /// Explicitly open and start the current default output endpoint.
    pub fn open_default() -> Result<Self, OpenError> {
        let endpoint = cpal::default_host()
            .default_output_device()
            .ok_or(OpenError::NoDefaultEndpoint)?;
        let supported = endpoint.default_output_config()?;
        let config = supported.config();
        let rate = NonZeroU32::new(config.sample_rate).ok_or(OpenError::InvalidEndpointConfig)?;
        let channels = NonZeroU16::new(config.channels).ok_or(OpenError::InvalidEndpointConfig)?;
        let (input, renderer) = pcm_queue(QUEUE_FRAMES, rate);
        let stream_failed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stream_failed);
        let stream = match supported.sample_format() {
            SampleFormat::U8 => build::<u8>(&endpoint, config, renderer, channels, flag),
            SampleFormat::I16 => build::<i16>(&endpoint, config, renderer, channels, flag),
            SampleFormat::I24 => build::<cpal::I24>(&endpoint, config, renderer, channels, flag),
            SampleFormat::I32 => build::<i32>(&endpoint, config, renderer, channels, flag),
            SampleFormat::I64 => build::<i64>(&endpoint, config, renderer, channels, flag),
            SampleFormat::F32 => build::<f32>(&endpoint, config, renderer, channels, flag),
            SampleFormat::F64 => build::<f64>(&endpoint, config, renderer, channels, flag),
            other => return Err(OpenError::UnsupportedEndpointFormat(other)),
        }?;
        stream.play()?;
        Ok(Self {
            _stream: stream,
            input,
            stream_failed,
        })
    }

    /// Queue left/right frames at 32,000 or 48,000 Hz without blocking.
    /// Returns the length of the accepted prefix when the queue is full.
    pub fn submit(
        &mut self,
        sample_rate_hz: u32,
        frames: &[[i16; 2]],
    ) -> Result<usize, UnsupportedSampleRate> {
        self.input.submit(sample_rate_hz, frames)
    }

    /// Reports an asynchronous endpoint error so the caller can reopen the stream.
    pub fn stream_failed(&self) -> bool {
        self.stream_failed.load(Ordering::Relaxed)
    }
}

fn build<T: SizedSample + FromSample<f32>>(
    endpoint: &cpal::Device,
    config: StreamConfig,
    mut renderer: PcmRenderer,
    channels: NonZeroU16,
    stream_failed: Arc<AtomicBool>,
) -> Result<Stream, cpal::Error> {
    endpoint.build_output_stream(
        config,
        move |samples: &mut [T], _| renderer.render(samples, channels, T::from_sample),
        move |_| stream_failed.store(true, Ordering::Relaxed),
        None,
    )
}
