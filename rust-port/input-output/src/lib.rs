// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop input mapping for the host UI thread.

#[cfg(windows)]
mod windows;

use std::ops::BitOr;

/// Wii Remote button levels in the WPAD bit layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WiiButtons(u16);

impl WiiButtons {
    pub const TWO: Self = Self(0x0001);
    pub const ONE: Self = Self(0x0002);
    pub const B: Self = Self(0x0004);
    pub const A: Self = Self(0x0008);
    pub const MINUS: Self = Self(0x0010);
    pub const HOME: Self = Self(0x0080);
    pub const LEFT: Self = Self(0x0100);
    pub const RIGHT: Self = Self(0x0200);
    pub const DOWN: Self = Self(0x0400);
    pub const UP: Self = Self(0x0800);
    pub const PLUS: Self = Self(0x1000);

    pub fn bits(self) -> u16 {
        self.0
    }

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for WiiButtons {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointer {
    /// Horizontal position from -1 at the left to +1 at the right.
    pub x: f32,
    /// Vertical position from -1 at the top to +1 at the bottom.
    pub y: f32,
}

/// One sample of Wii Remote intent. The guest input backend supplies report timing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WiiControlIntent {
    pub buttons: WiiButtons,
    pub pointer: Option<Pointer>,
    /// One pulse on a deliberate shake-key press.
    pub shake: bool,
}

/// The rendered rectangle in client coordinates, excluding the surrounding bars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentRect {
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

impl ContentRect {
    /// Match minifb's Windows `AspectRatioStretch` sizing and centering.
    pub fn fit(window: (usize, usize), frame: (usize, usize)) -> Option<Self> {
        let (window_width, window_height) = window;
        let (frame_width, frame_height) = frame;
        if [window_width, window_height, frame_width, frame_height].contains(&0) {
            return None;
        }
        let frame_aspect = frame_width as f32 / frame_height as f32;
        let window_aspect = window_width as f32 / window_height as f32;
        let (width, height) = if frame_aspect > window_aspect {
            (
                window_width,
                ((window_width as f32 / frame_aspect) as usize).min(window_height),
            )
        } else {
            (
                ((window_height as f32 * frame_aspect) as usize).min(window_width),
                window_height,
            )
        };
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self {
            left: (window_width - width) / 2,
            top: (window_height - height) / 2,
            width,
            height,
        })
    }

    pub fn normalize(self, cursor: (f32, f32)) -> Option<Pointer> {
        let (x, y) = (cursor.0 - self.left as f32, cursor.1 - self.top as f32);
        let (width, height) = (self.width as f32, self.height as f32);
        if !(0.0..width).contains(&x) || !(0.0..height).contains(&y) {
            return None;
        }
        Some(Pointer {
            x: 2.0 * (x / width) - 1.0,
            y: 2.0 * (y / height) - 1.0,
        })
    }
}

/// A single window-local snapshot. Mouse button levels stay separate from
/// keyboard levels so a click over a bar cannot interfere with keyboard input.
#[derive(Clone, Copy, Debug, Default)]
pub struct DesktopSample {
    pub focused: bool,
    pub keyboard_buttons: WiiButtons,
    pub mouse_buttons: WiiButtons,
    pub shake_held: bool,
    pub cursor: Option<(f32, f32)>,
    pub content: Option<ContentRect>,
}

#[derive(Default)]
pub struct DesktopMapper {
    was_focused: bool,
    blocked_keyboard: u16,
    blocked_mouse: u16,
    blocked_shake: bool,
    shake_was_held: bool,
}

impl DesktopMapper {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Feed one sample after pumping window events. Exposed for other desktop hosts.
    pub fn update(&mut self, sample: DesktopSample) -> WiiControlIntent {
        if !sample.focused {
            self.reset();
            return WiiControlIntent::default();
        }
        let raw_keyboard = sample.keyboard_buttons.bits();
        let raw_mouse = sample.mouse_buttons.bits();
        let pointer = sample
            .cursor
            .zip(sample.content)
            .and_then(|(cursor, content)| content.normalize(cursor));
        // Sampled button states can survive deactivation when their release
        // happened in another window. Require a release before rearming them.
        if !self.was_focused {
            self.blocked_keyboard = raw_keyboard;
            self.blocked_mouse = raw_mouse;
            self.blocked_shake = sample.shake_held;
            self.was_focused = true;
        }
        self.blocked_keyboard &= raw_keyboard;
        self.blocked_mouse &= raw_mouse;
        self.blocked_shake &= sample.shake_held;
        // A click that starts outside the content is suppressed until released.
        if pointer.is_none() {
            self.blocked_mouse |= raw_mouse;
        }
        let shake_held = sample.shake_held && !self.blocked_shake;
        let shake = shake_held && !self.shake_was_held;
        self.shake_was_held = shake_held;
        WiiControlIntent {
            buttons: WiiButtons(
                (raw_keyboard & !self.blocked_keyboard) | (raw_mouse & !self.blocked_mouse),
            ),
            pointer,
            shake,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide_sample() -> DesktopSample {
        DesktopSample {
            focused: true,
            content: ContentRect::fit((1600, 900), (640, 480)),
            cursor: Some((800.0, 450.0)),
            ..Default::default()
        }
    }

    #[test]
    fn centers_pointer_with_pillarboxing_and_letterboxing() {
        let pillarbox = wide_sample().content.unwrap();
        assert_eq!(
            (
                pillarbox.left,
                pillarbox.top,
                pillarbox.width,
                pillarbox.height
            ),
            (200, 0, 1200, 900)
        );
        assert_eq!(
            pillarbox.normalize((800.0, 450.0)),
            Some(Pointer { x: 0.0, y: 0.0 })
        );
        assert_eq!(
            pillarbox.normalize((200.0, 0.0)),
            Some(Pointer { x: -1.0, y: -1.0 })
        );
        assert_eq!(pillarbox.normalize((199.0, 450.0)), None);
        assert_eq!(pillarbox.normalize((1400.0, 450.0)), None);

        let letterbox = ContentRect::fit((800, 601), (1280, 720)).unwrap();
        assert_eq!(
            (
                letterbox.left,
                letterbox.top,
                letterbox.width,
                letterbox.height
            ),
            (0, 75, 800, 450)
        );
        assert_eq!(
            letterbox.normalize((400.0, 300.0)),
            Some(Pointer { x: 0.0, y: 0.0 })
        );
        assert_eq!(letterbox.normalize((400.0, 74.0)), None);
        assert_eq!(letterbox.normalize((f32::NAN, 100.0)), None);
        assert_eq!(ContentRect::fit((800, 0), (640, 480)), None);
    }

    #[test]
    fn focus_loss_clears_levels_and_rearms_after_release() {
        let mut mapper = DesktopMapper::default();
        let mut sample = wide_sample();
        mapper.update(sample);
        sample.keyboard_buttons = WiiButtons::LEFT | WiiButtons::ONE;
        sample.mouse_buttons = WiiButtons::A;
        let intent = mapper.update(sample);
        assert_eq!(intent.buttons.bits(), 0x010a);
        assert_eq!(mapper.update(sample), intent);
        sample.focused = false;
        assert_eq!(mapper.update(sample), WiiControlIntent::default());
        sample.focused = true;
        assert_eq!(mapper.update(sample).buttons, WiiButtons::default());
        sample.keyboard_buttons = WiiButtons::UP;
        assert_eq!(mapper.update(sample).buttons, WiiButtons::UP);
        sample.mouse_buttons = WiiButtons::default();
        mapper.update(sample);
        sample.mouse_buttons = WiiButtons::A;
        assert_eq!(
            mapper.update(sample).buttons,
            WiiButtons::UP | WiiButtons::A
        );
    }

    #[test]
    fn mouse_movement_and_focus_changes_do_not_generate_shake() {
        let mut mapper = DesktopMapper::default();
        let mut sample = wide_sample();
        assert!(!mapper.update(sample).shake);
        sample.cursor = Some((250.0, 448.0));
        assert!(!mapper.update(sample).shake);
        sample.shake_held = true;
        assert!(mapper.update(sample).shake);
        assert!(!mapper.update(sample).shake);
        sample.focused = false;
        assert!(!mapper.update(sample).shake);
        sample.focused = true;
        assert!(!mapper.update(sample).shake);
        sample.shake_held = false;
        assert!(!mapper.update(sample).shake);
        sample.shake_held = true;
        assert!(mapper.update(sample).shake);
    }

    #[test]
    fn a_click_on_the_bars_does_not_turn_into_a_press_when_cursor_reenters() {
        let mut mapper = DesktopMapper::default();
        let mut sample = wide_sample();
        mapper.update(sample);
        sample.cursor = Some((199.0, 450.0));
        sample.mouse_buttons = WiiButtons::A;
        sample.keyboard_buttons = WiiButtons::B;
        let intent = mapper.update(sample);
        assert_eq!(intent.pointer, None);
        assert_eq!(intent.buttons, WiiButtons::B);
        sample.cursor = Some((800.0, 450.0));
        assert_eq!(mapper.update(sample).buttons, WiiButtons::B);
        sample.mouse_buttons = WiiButtons::default();
        mapper.update(sample);
        sample.mouse_buttons = WiiButtons::A;
        assert_eq!(mapper.update(sample).buttons, WiiButtons::A | WiiButtons::B);
    }
}
