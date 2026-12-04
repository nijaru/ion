use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Escape,
    Enter,
    ShiftEnter,
    AltEnter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    ToggleFullscreen,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TermEvent {
    Key(Key),
    Paste(String),
    Resize(u16, u16),
}

const PASTE_LIMIT: usize = 1024 * 1024;
const SEQUENCE_LIMIT: usize = 64;
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    paste: Option<Paste>,
    discarding_csi: bool,
}

#[derive(Default)]
struct Paste {
    text: Vec<u8>,
    marker: usize,
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<TermEvent> {
        self.buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut i = 0;
        while i < self.buf.len() {
            if let Some(paste) = &mut self.paste {
                let c = self.buf[i];
                i += 1;
                if c == PASTE_END[paste.marker] {
                    paste.marker += 1;
                    if paste.marker == PASTE_END.len() {
                        events.push(TermEvent::Paste(
                            String::from_utf8_lossy(&paste.text).into_owned(),
                        ));
                        self.paste = None;
                    }
                } else {
                    for &b in &PASTE_END[..paste.marker] {
                        paste.push(b);
                    }
                    paste.marker = usize::from(c == PASTE_END[0]);
                    if paste.marker == 0 {
                        paste.push(c);
                    }
                }
                continue;
            }
            if self.discarding_csi {
                let c = self.buf[i];
                self.discarding_csi = (0x20..=0x3f).contains(&c);
                if (0x20..=0x7e).contains(&c) {
                    i += 1;
                    continue;
                }
            }
            let s = &self.buf[i..];
            if matches!(s, [27, b'[' | b'O', rest @ ..]
                if rest.len() >= SEQUENCE_LIMIT
                    && rest[..SEQUENCE_LIMIT].iter().all(|c| (0x20..=0x3f).contains(c)))
            {
                self.discarding_csi = true;
                i += SEQUENCE_LIMIT + 2;
                continue;
            }
            let Some((n, key)) = decode(s) else {
                break;
            };
            if &s[..n] == b"\x1b[200~" {
                self.paste = Some(Paste::default());
            } else if let Some(key) = key {
                events.push(TermEvent::Key(key));
            }
            i += n;
        }
        self.buf.drain(..i);
        events
    }

    pub fn expire_escape(&mut self) -> Option<TermEvent> {
        let escape = self.buf == b"\x1b";
        self.discarding_csi = false;
        if self.buf.starts_with(b"\x1b") {
            self.buf.clear();
        }
        escape.then_some(TermEvent::Key(Key::Escape))
    }

    #[cfg(unix)]
    pub(crate) fn awaiting_escape(&self) -> bool {
        self.discarding_csi || self.buf.starts_with(b"\x1b")
    }

    #[cfg(unix)]
    pub(crate) fn awaiting_paste(&self) -> bool {
        self.paste.is_some()
    }

    #[cfg(unix)]
    pub(crate) fn expire_paste(&mut self) -> Option<TermEvent> {
        let mut paste = self.paste.take()?;
        for &b in &PASTE_END[..paste.marker] {
            paste.push(b);
        }
        Some(TermEvent::Paste(
            String::from_utf8_lossy(&paste.text).into_owned(),
        ))
    }

    #[cfg(unix)]
    pub(crate) fn finish(&mut self) -> Option<TermEvent> {
        self.expire_paste()
            .or_else(|| self.expire_escape())
            .or_else(|| {
                (!std::mem::take(&mut self.buf).is_empty())
                    .then_some(TermEvent::Key(Key::Char('�')))
            })
    }
}

impl Paste {
    fn push(&mut self, b: u8) {
        if self.text.len() < PASTE_LIMIT {
            self.text.push(b);
        }
    }
}

fn decode(s: &[u8]) -> Option<(usize, Option<Key>)> {
    match s {
        [27] => None,
        [27, b'[' | b'O', rest @ ..] => {
            for (i, &c) in rest.iter().take(SEQUENCE_LIMIT).enumerate() {
                if (0x40..=0x7e).contains(&c) {
                    return Some((i + 3, sequence(&rest[..i], c)));
                }
                if !(0x20..=0x3f).contains(&c) {
                    return Some((i + 2, None));
                }
            }
            None
        }
        [27, b'\r' | b'\n', ..] => Some((2, Some(Key::AltEnter))),
        [27, ..] => Some((1, Some(Key::Escape))),
        [c, ..] if *c < 0x80 => Some((1, code(u32::from(*c), 0))),
        [c, ..] => {
            let n = match c {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return Some((1, Some(Key::Char('�')))),
            };
            let len = n.min(s.len());
            match std::str::from_utf8(&s[..len]) {
                Ok(v) => Some((n, v.chars().next().map(Key::Char))),
                Err(err) if err.error_len().is_some() => {
                    Some((err.error_len()?, Some(Key::Char('�'))))
                }
                Err(_) => None,
            }
        }
        [] => None,
    }
}

fn sequence(params: &[u8], end: u8) -> Option<Key> {
    let mut parts = std::str::from_utf8(params).ok()?.split(';');
    let first = parts.next().unwrap_or_default();
    let mut mods = parts.next().unwrap_or("1").split(':');
    let flags = mods.next()?.parse::<u32>().ok()?.saturating_sub(1);
    if mods.next() == Some("3") {
        return None;
    }
    match end {
        b'A' => Some(Key::Up),
        b'B' => Some(Key::Down),
        b'C' => Some(Key::Right),
        b'D' => Some(Key::Left),
        b'H' => Some(Key::Home),
        b'F' => Some(Key::End),
        b'u' => {
            let mut keys = first.split(':');
            let base = keys.next()?.parse().ok()?;
            let shifted = keys.next().and_then(|key| key.parse().ok());
            let n = if flags & 5 == 1 {
                shifted.unwrap_or(base)
            } else {
                base
            };
            code(n, flags)
        }
        b'~' => match first {
            "1" | "7" => Some(Key::Home),
            "3" => Some(Key::Delete),
            "4" | "8" => Some(Key::End),
            "5" => Some(Key::PageUp),
            "6" => Some(Key::PageDown),
            "21" => Some(Key::ToggleFullscreen),
            "27" => code(parts.next()?.parse().ok()?, flags),
            _ => None,
        },
        _ => None,
    }
}

fn code(n: u32, mods: u32) -> Option<Key> {
    match n {
        13 | 10 if mods & 2 != 0 => Some(Key::AltEnter),
        10 | 13 if mods & 1 != 0 => Some(Key::ShiftEnter),
        10 | 13 => Some(Key::Enter),
        27 => Some(Key::Escape),
        8 | 127 => Some(Key::Backspace),
        57373 => Some(Key::ToggleFullscreen),
        57349 => Some(Key::Delete),
        57350 => Some(Key::Left),
        57351 => Some(Key::Right),
        57352 => Some(Key::Up),
        57353 => Some(Key::Down),
        57354 => Some(Key::PageUp),
        57355 => Some(Key::PageDown),
        57356 => Some(Key::Home),
        57357 => Some(Key::End),
        1..=26 => Some(Key::Ctrl(char::from_u32(n + 96)?)),
        32.. if !(57344..=63743).contains(&n) => {
            let c = char::from_u32(n)?;
            if mods & 4 != 0 {
                Some(Key::Ctrl(c.to_ascii_lowercase()))
            } else {
                Some(Key::Char(c))
            }
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Paint {
    Immediate,
    Stream,
}

pub struct FrameScheduler {
    interval: Duration,
    last_stream: Option<Instant>,
    immediate: bool,
    stream: bool,
}

impl Default for FrameScheduler {
    fn default() -> Self {
        Self::new(Duration::from_millis(16))
    }
}

impl FrameScheduler {
    pub const INPUT_BATCH: usize = 32;

    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_stream: None,
            immediate: true,
            stream: false,
        }
    }

    pub fn immediate(&mut self) {
        self.immediate = true;
    }

    pub fn stream(&mut self) {
        self.stream = true;
    }

    pub fn take(&mut self, now: Instant) -> Option<Paint> {
        let due = self
            .last_stream
            .is_none_or(|last| now.duration_since(last) >= self.interval);
        if self.stream && due {
            self.last_stream = Some(now);
            self.immediate = false;
            self.stream = false;
            return Some(Paint::Stream);
        }
        if std::mem::take(&mut self.immediate) {
            return Some(Paint::Immediate);
        }
        None
    }
}
