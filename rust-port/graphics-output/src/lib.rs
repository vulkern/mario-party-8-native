// SPDX-License-Identifier: GPL-3.0-or-later
//! Host presentation of tightly packed RGBA8 frames.

pub mod pacing;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use mp8_input_output::{Pointer, WiiButtons, WiiControlIntent};
#[cfg(windows)]
pub use windows::WindowsPresenter;

use std::{error::Error, fmt};

#[derive(Debug)]
pub enum PresentationError {
    InvalidSize,
    InvalidRgbaLength {
        expected: usize,
        actual: usize,
    },
    Allocation,
    #[cfg(windows)]
    Window(minifb::Error),
}

impl fmt::Display for PresentationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize => f.write_str("invalid presentation frame or window dimensions"),
            Self::InvalidRgbaLength { expected, actual } => {
                write!(f, "RGBA frame needs {expected} bytes, got {actual}")
            }
            Self::Allocation => f.write_str("could not allocate presentation buffer"),
            #[cfg(windows)]
            Self::Window(error) => write!(f, "Windows frame presentation failed: {error}"),
        }
    }
}

impl Error for PresentationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            #[cfg(windows)]
            Self::Window(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(windows)]
impl From<minifb::Error> for PresentationError {
    fn from(error: minifb::Error) -> Self {
        Self::Window(error)
    }
}

#[cfg(any(windows, test))]
fn pixel_count(width: usize, height: usize) -> Result<usize, PresentationError> {
    let max_dimension = i32::MAX as usize;
    if width == 0 || height == 0 || width > max_dimension || height > max_dimension {
        return Err(PresentationError::InvalidSize);
    }
    width
        .checked_mul(height)
        .ok_or(PresentationError::InvalidSize)
}

#[cfg(any(windows, test))]
fn validated_pixel_count(
    width: usize,
    height: usize,
    rgba: &[u8],
) -> Result<usize, PresentationError> {
    let count = pixel_count(width, height)?;
    let expected = count.checked_mul(4).ok_or(PresentationError::InvalidSize)?;
    if rgba.len() != expected {
        return Err(PresentationError::InvalidRgbaLength {
            expected,
            actual: rgba.len(),
        });
    }
    Ok(count)
}

#[cfg(any(windows, test))]
fn pack_rgb(rgba: &[u8], output: &mut [u32]) {
    for (input, pixel) in rgba.chunks_exact(4).zip(output) {
        *pixel = u32::from_be_bytes([0, input[0], input[1], input[2]]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_rgba_rows_in_native_window_color_order() {
        let rgba = [
            0xff, 0, 0, 1, 0, 0xff, 0, 2, 0, 0, 0xff, 3, 0x12, 0x34, 0x56, 0,
        ];
        let mut pixels = [0; 4];
        assert_eq!(validated_pixel_count(2, 2, &rgba).unwrap(), pixels.len());
        pack_rgb(&rgba, &mut pixels);
        assert_eq!(pixels, [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0x0012_3456]);
    }

    #[test]
    fn rejects_zero_dimensions_and_nonpacked_input() {
        assert!(matches!(
            validated_pixel_count(1, 0, &[]),
            Err(PresentationError::InvalidSize)
        ));
        assert!(matches!(
            validated_pixel_count(usize::MAX, 2, &[]),
            Err(PresentationError::InvalidSize)
        ));
        assert!(matches!(
            validated_pixel_count(1, 2, &[0; 4]),
            Err(PresentationError::InvalidRgbaLength {
                expected: 8,
                actual: 4
            })
        ));
        assert!(matches!(
            validated_pixel_count(1, 2, &[0; 12]),
            Err(PresentationError::InvalidRgbaLength {
                expected: 8,
                actual: 12
            })
        ));
    }
}
