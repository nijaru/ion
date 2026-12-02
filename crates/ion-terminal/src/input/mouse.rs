use termwiz::input as term_input;

use super::{Modifiers, decode_modifiers};

/// Mouse input in zero-based terminal viewport cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    kind: MouseKind,
    column: u16,
    row: u16,
    modifiers: Modifiers,
}

/// Button IDs are SGR codes with modifier and motion bits removed: 0 is
/// left, 1 is middle, 2 is right, and 128–131 are additional buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
    Press(u8),
    Drag(u8),
    /// Button 3 is a generic release without button identity.
    Release(u8),
    Move,
}

impl MouseEvent {
    #[must_use]
    pub const fn kind(&self) -> MouseKind {
        self.kind
    }

    #[must_use]
    pub const fn column(&self) -> u16 {
        self.column
    }

    #[must_use]
    pub const fn row(&self) -> u16 {
        self.row
    }

    #[must_use]
    pub const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub(super) fn from_legacy(mouse: &term_input::MouseEvent) -> Self {
        use term_input::MouseButtons as Button;
        let buttons = &mouse.mouse_buttons;
        let positive = buttons.contains(Button::WHEEL_POSITIVE);
        let kind = if buttons.contains(Button::VERT_WHEEL) {
            if positive {
                MouseKind::ScrollUp
            } else {
                MouseKind::ScrollDown
            }
        } else if buttons.contains(Button::HORZ_WHEEL) {
            if positive {
                MouseKind::ScrollRight
            } else {
                MouseKind::ScrollLeft
            }
        } else if buttons.contains(Button::LEFT) {
            MouseKind::Press(0)
        } else if buttons.contains(Button::RIGHT) {
            MouseKind::Press(2)
        } else if buttons.contains(Button::MIDDLE) {
            MouseKind::Press(1)
        } else {
            MouseKind::Move
        };
        Self {
            kind,
            column: mouse.x.saturating_sub(1),
            row: mouse.y.saturating_sub(1),
            modifiers: decode_modifiers(mouse.modifiers),
        }
    }
}

// At most three digits for Cb, five per u16 cell coordinate, and two separators.
const MAX_BODY: usize = 3 + 1 + 5 + 1 + 5;

/// A bounded candidate after `CSI <`. No part of it may be replayed as keys.
#[derive(Debug, Default)]
pub(super) struct SgrMouse {
    body: [u8; MAX_BODY],
    len: usize,
}

impl SgrMouse {
    pub(super) fn push(&mut self, byte: u8) -> bool {
        let Some(slot) = self.body.get_mut(self.len) else {
            return false;
        };
        *slot = byte;
        self.len += 1;
        true
    }

    pub(super) fn finish(&self, final_byte: u8) -> Option<MouseEvent> {
        let mut fields = self.body[..self.len].split(|&byte| byte == b';');
        let cb = u8::try_from(decimal(fields.next()?)?).ok()?;
        let column = decimal(fields.next()?)?.checked_sub(1)?;
        let row = decimal(fields.next()?)?.checked_sub(1)?;
        if fields.next().is_some() {
            return None;
        }

        let mut modifiers = Modifiers::NONE;
        for (bit, flag) in [
            (4, Modifiers::SHIFT),
            (8, Modifiers::ALT),
            (16, Modifiers::CONTROL),
        ] {
            if cb & bit != 0 {
                modifiers |= flag;
            }
        }
        let code = cb & !(4 | 8 | 16);
        let kind = match (final_byte, code) {
            (b'M', 0..=2 | 128..=131) => MouseKind::Press(code),
            (b'M', 32..=34 | 160..=163) => MouseKind::Drag(code & !32),
            (b'M', 35) => MouseKind::Move,
            // Like Pi, honor the release terminator even if the motion bit
            // remains set, and preserve a generic release as button 3.
            (b'm', 0..=3 | 32..=35 | 128..=131 | 160..=163) => MouseKind::Release(code & !32),
            (b'M', 64) => MouseKind::ScrollUp,
            (b'M', 65) => MouseKind::ScrollDown,
            (b'M', 66) => MouseKind::ScrollLeft,
            (b'M', 67) => MouseKind::ScrollRight,
            _ => return None,
        };
        Some(MouseEvent {
            kind,
            column,
            row,
            modifiers,
        })
    }
}

fn decimal(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}
