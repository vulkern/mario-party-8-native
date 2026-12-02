// SPDX-License-Identifier: GPL-3.0-or-later

use minifb::{Key, MouseButton, MouseMode, Window};

use crate::{ContentRect, DesktopMapper, DesktopSample, WiiButtons, WiiControlIntent};

const KEY_BINDINGS: [(Key, WiiButtons); 11] = [
    (Key::Enter, WiiButtons::A),
    (Key::Backspace, WiiButtons::B),
    (Key::Key1, WiiButtons::ONE),
    (Key::Key2, WiiButtons::TWO),
    (Key::Equal, WiiButtons::PLUS),
    (Key::Minus, WiiButtons::MINUS),
    (Key::Home, WiiButtons::HOME),
    (Key::Left, WiiButtons::LEFT),
    (Key::Right, WiiButtons::RIGHT),
    (Key::Up, WiiButtons::UP),
    (Key::Down, WiiButtons::DOWN),
];

impl DesktopMapper {
    /// Sample only the specified active window, after the presenter pumps events.
    /// Left and right mouse are Wii A and B. Space requests one shake on press.
    /// Use the aspect ratio of the displayed frame for pointer mapping.
    pub fn sample_window(
        &mut self,
        window: &Window,
        presented_frame: Option<(usize, usize)>,
    ) -> WiiControlIntent {
        if !window.is_open() || !window.is_active() {
            return self.update(DesktopSample::default());
        }
        let keyboard_buttons = KEY_BINDINGS
            .into_iter()
            .filter(|(key, _)| window.is_key_down(*key))
            .fold(WiiButtons::default(), |mask, (_, button)| mask | button);
        let mouse_buttons = [
            (MouseButton::Left, WiiButtons::A),
            (MouseButton::Right, WiiButtons::B),
        ]
        .into_iter()
        .filter(|(mouse, _)| window.get_mouse_down(*mouse))
        .fold(WiiButtons::default(), |mask, (_, button)| mask | button);
        self.update(DesktopSample {
            focused: true,
            keyboard_buttons,
            mouse_buttons,
            shake_held: window.is_key_down(Key::Space),
            cursor: window.get_unscaled_mouse_pos(MouseMode::Discard),
            content: presented_frame.and_then(|frame| ContentRect::fit(window.get_size(), frame)),
        })
    }
}
