use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

#[derive(Clone, Default)]
pub struct Modes(Arc<AtomicU8>);

impl Modes {
    pub const INLINE_KITTY: u8 = 1;
    pub const ALT: u8 = 2;
    pub const ALT_KITTY: u8 = 4;
    pub const PASTE: u8 = 8;
    pub const MOUSE: u8 = 16;
    pub const MOUSE_FORMAT_ON: &[u8] = b"\x1b[?1006h";
    pub const MOUSE_OFF: &[u8] = b"\x1b[?1002l\x1b[?1006l";

    pub fn get(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, flags: u8) {
        self.0.store(flags, Ordering::Relaxed);
    }

    pub fn reset(&self, newline: bool) -> Vec<u8> {
        let flags = self.get();
        let mut buf = b"\x18\x1b[?2026l".to_vec();
        for (flag, seq) in [
            (Modes::MOUSE, Modes::MOUSE_OFF),
            (Modes::ALT_KITTY, b"\x1b[<u".as_slice()),
            (Modes::ALT, b"\x1b[?1049l"),
            (Modes::INLINE_KITTY, b"\x1b[<u"),
            (Modes::PASTE, b"\x1b[?2004l"),
        ] {
            if flags & flag != 0 {
                buf.extend_from_slice(seq);
            }
        }
        buf.extend_from_slice(if newline {
            b"\x1b[?7h\x1b[0m\x1b[?25h\r\n"
        } else {
            b"\x1b[?7h\x1b[0m\x1b[?25h\r"
        });
        buf
    }
}
