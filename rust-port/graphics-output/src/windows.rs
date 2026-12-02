// SPDX-License-Identifier: GPL-3.0-or-later

use minifb::{ScaleMode, Window, WindowOptions};
use mp8_input_output::{DesktopMapper, WiiControlIntent};

use crate::{PresentationError, pack_rgb, pixel_count, validated_pixel_count};

/// A resizable Windows window that scales the source frame with black bars
/// where necessary. Create and use it on the same UI thread.
///
/// The caller is responsible for pacing and polling if no new frame is available.
pub struct WindowsPresenter {
    // The Windows backend may repaint from the last submitted buffer until
    // another one is installed. Drop the window before the pixels it uses.
    window: Window,
    pixels: Vec<u32>,
    dimensions: Option<(usize, usize)>,
    input: DesktopMapper,
}

impl WindowsPresenter {
    pub fn new(
        title: &str,
        initial_width: usize,
        initial_height: usize,
    ) -> Result<Self, PresentationError> {
        pixel_count(initial_width, initial_height)?;
        let mut window = Window::new(
            title,
            initial_width,
            initial_height,
            WindowOptions {
                resize: true,
                scale_mode: ScaleMode::AspectRatioStretch,
                ..WindowOptions::default()
            },
        )?;
        window.set_target_fps(0);
        window.set_background_color(0, 0, 0);
        Ok(Self {
            window,
            pixels: Vec::new(),
            dimensions: None,
            input: DesktopMapper::default(),
        })
    }

    /// Present the entire frame and pump window events. Returns whether the window is still open.
    /// Pass the bytes and dimensions returned by the VI capture.
    pub fn present(
        &mut self,
        width: usize,
        height: usize,
        rgba: &[u8],
    ) -> Result<bool, PresentationError> {
        if !self.window.is_open() {
            return Ok(false);
        }
        let count = validated_pixel_count(width, height, rgba)?;
        if count > self.pixels.capacity() {
            let mut next = Vec::new();
            next.try_reserve_exact(count)
                .map_err(|_| PresentationError::Allocation)?;
            next.resize(count, 0);
            pack_rgb(rgba, &mut next);
            self.window.update_with_buffer(&next, width, height)?;
            self.pixels = next;
        } else {
            self.pixels.resize(count, 0);
            pack_rgb(rgba, &mut self.pixels);
            self.window
                .update_with_buffer(&self.pixels, width, height)?;
        }
        self.dimensions = Some((width, height));
        Ok(self.window.is_open())
    }

    /// Pump window events and repaint the last frame if present.
    /// Returns whether the window is still open.
    pub fn poll_events(&mut self) -> Result<bool, PresentationError> {
        if !self.window.is_open() {
            return Ok(false);
        }
        if let Some((width, height)) = self.dimensions {
            self.window
                .update_with_buffer(&self.pixels, width, height)?;
        } else {
            self.window.update();
        }
        Ok(self.window.is_open())
    }

    /// Sample Wii Remote intent from this focused window after `present` or
    /// `poll_events`. The pointer is unavailable until a frame is presented.
    pub fn sample_wii_input(&mut self) -> WiiControlIntent {
        self.input.sample_window(&self.window, self.dimensions)
    }
}
