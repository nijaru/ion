use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    CtrlShift(char),
    AltChar(char),
    AltUp,
    AltDown,
    JumpBack,
    WordLeft,
    WordRight,
    DeleteWordBack,
    DeleteWordForward,
    Escape,
    Enter,
    ShiftEnter,
    Tab,
    ShiftTab,
    AltEnter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    CtrlUp,
    CtrlDown,
    CtrlHome,
    CtrlEnd,
    PageUp,
    PageDown,
    ToggleFullscreen,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pointer {
    Down,
    Drag,
    Up,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TermEvent {
    Key(Key),
    Repeat(Key),
    Paste(String),
    PasteTooLarge,
    PasteAborted,
    MouseWheel(i16),
    Pointer { kind: Pointer, x: u16, y: u16 },
    Resize(u16, u16),
}

pub const PASTE_LIMIT: usize = 1024 * 1024;
const SEQUENCE_LIMIT: usize = 64;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    paste: Option<Paste>,
    delayed_opener: Option<&'static [u8]>,
    discarding_csi: bool,
    colors: Option<crate::palette::Reports>,
}

#[derive(Default)]
struct Paste {
    last_input: Option<Instant>,
    recovery_key: bool,
    text: Vec<u8>,
    marker: Vec<u8>,
    overflow: bool,
    aborted: bool,
}

impl Decoder {
    pub fn expect_colors(&mut self) {
        self.colors = Some(crate::palette::Reports::default());
    }

    pub fn palette(&self) -> Option<crate::palette::Palette> {
        self.colors.as_ref()?.palette()
    }

    pub fn input_pending(&self) -> bool {
        self.paste.is_some() || !self.buf.is_empty() || self.discarding_csi
    }

    /// A cursor probe must leave possible paste payloads entirely to the decoder.
    pub fn may_contain_paste(&self, bytes: &[u8]) -> bool {
        self.input_pending()
            || self
                .delayed_opener
                .is_some_and(|suffix| bytes.starts_with(suffix))
            || bytes.windows(PASTE_START.len()).any(|s| s == PASTE_START)
    }

    pub fn stalled_paste(&self, now: Instant) -> bool {
        self.paste
            .as_ref()
            .and_then(|paste| paste.last_input)
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(1))
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<TermEvent> {
        self.feed_at(bytes, Instant::now())
    }

    pub fn feed_at(&mut self, bytes: &[u8], now: Instant) -> Vec<TermEvent> {
        // Silence alone never releases quarantine. Only a fresh, isolated
        // Ctrl+C after a stall can substitute for a missing end delimiter.
        let stalled = self.stalled_paste(now);
        self.buf.extend_from_slice(bytes);
        // A lone ESC has to be delivered on timeout. Still recognize a delayed
        // paste suffix; on mismatch decode the bytes literally, not as Alt/CSI.
        if let Some(suffix) = self.delayed_opener {
            if self.buf.starts_with(suffix) {
                self.buf.drain(..suffix.len());
                self.paste = Some(Paste::default());
            } else if suffix.starts_with(&self.buf) {
                return Vec::new();
            }
            self.delayed_opener = None;
        }
        let mut events = Vec::new();
        let mut i = 0;
        while i < self.buf.len() {
            if let Some(paste) = &mut self.paste {
                let c = self.buf[i];
                i += 1;
                if let Some(event) = paste.feed(c, stalled && i == 1, i == self.buf.len()) {
                    events.push(event);
                    self.paste = None;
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
            // Keep OSC replies out of the key stream, including replies that
            // arrive after the initial paint. Pasted bytes bypass this branch.
            if let Some(colors) = &mut self.colors
                && let Some(body) = s.strip_prefix(b"\x1b]")
            {
                match colors.consume(body) {
                    Some(0) => break,
                    Some(n) => {
                        i += 2 + n;
                        continue;
                    }
                    None => {}
                }
            }
            let Some((n, event)) = decode(s) else {
                break;
            };
            if &s[..n] == PASTE_START {
                self.paste = Some(Paste::default());
            } else if let Some(event) = event {
                events.push(event);
            }
            i += n;
        }
        self.buf.drain(..i);
        if !bytes.is_empty()
            && let Some(paste) = &mut self.paste
        {
            paste.last_input = Some(now);
        }
        events
    }

    pub fn expire_escape(&mut self) -> Vec<TermEvent> {
        if let Some(suffix) = self.delayed_opener {
            // Release the literal ASCII now, but keep watching for the rest
            // of the delimiter. A second stall must not turn pasted CR into Enter.
            self.delayed_opener = Some(&suffix[self.buf.len()..]);
            return self
                .buf
                .drain(..)
                .map(|b| TermEvent::Key(Key::Char(char::from(b))))
                .collect();
        }
        if self.buf == b"\x1b\x1b[" {
            // Alt+arrow timed out, but the second ESC may still open a paste.
            self.buf.remove(0);
            return vec![TermEvent::Key(Key::Escape)];
        }
        if self.colors.is_some() && self.buf == b"\x1b]" {
            self.buf.clear();
            return vec![TermEvent::Key(Key::AltChar(']'))];
        }
        // Two escapes can prefix Alt+Up/Down. Once the sequence times out,
        // deliver both presses rather than treating them as one dismissal.
        if matches!(self.buf.as_slice(), [27] | [27, 27]) {
            let count = self.buf.len();
            self.delayed_opener = Some(&PASTE_START[1..]);
            self.buf.clear();
            return vec![TermEvent::Key(Key::Escape); count];
        }
        if self.awaiting_escape() {
            self.buf.clear();
        }
        Vec::new()
    }

    pub fn escape_timeout(&self) -> Option<Duration> {
        // A fragmented paste has already missed the short Escape deadline.
        // Allow slow links another inter-byte interval before replaying text.
        self.awaiting_escape()
            .then_some(if self.delayed_opener.is_some() {
                Duration::from_millis(200)
            } else {
                Duration::from_millis(40)
            })
    }

    pub fn awaiting_escape(&self) -> bool {
        if self.delayed_opener.is_some() {
            return !self.buf.is_empty();
        }
        self.buf.starts_with(b"\x1b")
            && !(self.colors.is_some() && self.buf.starts_with(b"\x1b]") && self.buf.len() > 2)
            && !self.buf.starts_with(b"\x1b[<")
            && (self.buf.len() == 1
                || !(PASTE_START.starts_with(&self.buf) || PASTE_END.starts_with(&self.buf)))
    }

    #[cfg(unix)]
    pub fn finish(&mut self) -> Vec<TermEvent> {
        if self.paste.take().is_some() {
            return vec![TermEvent::PasteAborted];
        }
        if self.delayed_opener.is_none() && !self.buf.starts_with(b"\x1b") && !self.buf.is_empty() {
            self.buf.clear();
            return vec![TermEvent::Key(Key::Char('�'))];
        }
        self.expire_escape()
    }
}

impl Paste {
    fn feed(&mut self, b: u8, stalled: bool, last: bool) -> Option<TermEvent> {
        if b == 3 {
            self.abort();
            return (stalled && last).then_some(TermEvent::PasteAborted);
        }
        if b == 27 {
            // A CSI-u press may span reads. Never complete a key that
            // started in the payload before the pause.
            self.recovery_key = stalled;
        }
        if self.marker.is_empty() && b != 27 {
            self.push(b);
            return None;
        }
        self.marker.push(b);
        if self.marker == PASTE_END {
            return Some(if self.aborted {
                TermEvent::PasteAborted
            } else if self.overflow {
                TermEvent::PasteTooLarge
            } else {
                TermEvent::Paste(String::from_utf8_lossy(&self.text).into_owned())
            });
        }
        if let [27, b'[', params @ .., end @ (b'u' | b'~')] = self.marker.as_slice()
            && sequence(params, *end) == Some(TermEvent::Key(Key::Ctrl('c')))
        {
            self.abort();
            return (self.recovery_key && last).then_some(TermEvent::PasteAborted);
        } else if !PASTE_END.starts_with(&self.marker)
            && !matches!(self.marker.as_slice(), [27, b'[', params @ ..]
                if params.len() < SEQUENCE_LIMIT
                    && params.iter().all(|b| (0x20..=0x3f).contains(b)))
        {
            let n = self.marker.len() - usize::from(b == 27);
            for i in 0..n {
                self.push(self.marker[i]);
            }
            self.marker.drain(..n);
        }
        None
    }

    fn abort(&mut self) {
        // Pasted bytes remain untrusted until the closing delimiter.
        self.aborted = true;
        self.text = Vec::new();
        self.marker.clear();
    }

    fn push(&mut self, b: u8) {
        if self.aborted || self.overflow {
            return;
        }
        if self.text.len() == PASTE_LIMIT {
            self.text.clear();
            self.overflow = true;
        } else {
            self.text.push(b);
        }
    }
}

fn decode(s: &[u8]) -> Option<(usize, Option<TermEvent>)> {
    match s {
        [27] | [27, 27] | [27, 27, b'[' | b'O'] => None,
        [27, 27, b'[' | b'O', b'A', ..] => Some((4, Some(TermEvent::Key(Key::AltUp)))),
        [27, 27, b'[' | b'O', b'B', ..] => Some((4, Some(TermEvent::Key(Key::AltDown)))),
        [27, b'O', b'M', ..] => Some((3, Some(TermEvent::Key(Key::Enter)))),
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
        [27, b'\r' | b'\n', ..] => Some((2, Some(TermEvent::Key(Key::AltEnter)))),
        [27, 8 | 127, ..] => Some((2, Some(TermEvent::Key(Key::DeleteWordBack)))),
        [27, 29, ..] => Some((2, Some(TermEvent::Key(Key::JumpBack)))),
        [27, 1..=26 | 31, ..] => Some((2, None)),
        [27, c, ..] if *c >= 32 => decode(&s[1..]).map(|(n, event)| {
            let event = match event {
                Some(TermEvent::Key(Key::Char(c))) => Some(TermEvent::Key(Key::AltChar(c))),
                _ => None,
            };
            (n + 1, event)
        }),
        [27, ..] => Some((1, Some(TermEvent::Key(Key::Escape)))),
        [c, ..] if *c < 0x80 => Some((1, code(u32::from(*c), 0).map(TermEvent::Key))),
        [c, ..] => {
            let n = match c {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return Some((1, Some(TermEvent::Key(Key::Char('�'))))),
            };
            let len = n.min(s.len());
            match std::str::from_utf8(&s[..len]) {
                Ok(v) => Some((n, v.chars().next().map(|c| TermEvent::Key(Key::Char(c))))),
                Err(err) if err.error_len().is_some() => {
                    Some((err.error_len()?, Some(TermEvent::Key(Key::Char('�')))))
                }
                Err(_) => None,
            }
        }
        [] => None,
    }
}

fn sequence(params: &[u8], end: u8) -> Option<TermEvent> {
    let params = std::str::from_utf8(params).ok()?;
    if let Some(mouse) = params.strip_prefix('<') {
        let mut parts = mouse.split(';');
        let button = parts.next()?.parse::<u8>().ok()?;
        let x = parts.next()?.parse::<u16>().ok()?.checked_sub(1)?;
        let y = parts.next()?.parse::<u16>().ok()?.checked_sub(1)?;
        if parts.next().is_some() {
            return None;
        }
        let kind = match (end, button & !(4 | 8 | 16)) {
            (b'M', 64) => return Some(TermEvent::MouseWheel(-1)),
            (b'M', 65) => return Some(TermEvent::MouseWheel(1)),
            (b'M', 0) => Pointer::Down,
            (b'M', 32) => Pointer::Drag,
            (b'm', 0) => Pointer::Up,
            _ => return None,
        };
        return Some(TermEvent::Pointer { kind, x, y });
    }
    let mut parts = params.split(';');
    let first = parts.next().unwrap_or_default();
    let modifiers = parts.next();
    // Cursor movement and positioning reports share these final bytes. Only
    // accept bare keys or the keyboard protocol's 1;modifier[:event] form.
    if matches!(end, b'A'..=b'D' | b'H' | b'F' | b'Z')
        && !params.is_empty()
        && (first != "1" || modifiers.is_none() || parts.next().is_some())
    {
        return None;
    }
    let mut mods = modifiers.unwrap_or("1").split(':');
    // Kitty reports Caps Lock and Num Lock even on otherwise unmodified keys.
    let bits = mods.next()?;
    if !bits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let flags = bits.parse::<u32>().ok()?.checked_sub(1)? & !(64 | 128);
    let event = match mods.next() {
        None | Some("1") => TermEvent::Key,
        Some("2") => TermEvent::Repeat,
        _ => return None, // Releases and unknown event kinds are not presses.
    };
    if mods.next().is_some() || flags & !15 != 0 {
        return None;
    }
    key_sequence(first, parts.next(), end, flags).map(event)
}

fn key_sequence(first: &str, extra: Option<&str>, end: u8, flags: u32) -> Option<Key> {
    // Only horizontal arrows (including Kitty keypad arrows) bind Super.
    // Reject everything else before dispatching text or modifier-blind shortcuts.
    if flags & 8 != 0 {
        return match (flags, end, first.split(':').next()?) {
            (8, b'D', _) | (8, b'u', "57350" | "57417") => Some(Key::Home),
            (8, b'C', _) | (8, b'u', "57351" | "57418") => Some(Key::End),
            _ => None,
        };
    }
    if flags & 6 == 6 {
        let bracket = match end {
            b'u' => first.split(':').next() == Some("93"),
            b'~' => first == "27" && extra == Some("93"),
            _ => false,
        };
        return (flags == 6 && bracket).then_some(Key::JumpBack);
    }
    match end {
        b'A' => code(57352, flags),
        b'B' => code(57353, flags),
        b'C' => code(57351, flags),
        b'D' => code(57350, flags),
        b'H' => code(57356, flags),
        b'F' => code(57357, flags),
        b'Z' => Some(Key::ShiftTab),
        b'u' => {
            let mut keys = first.split(':');
            let base = keys.next()?.parse().ok()?;
            let shifted = keys.next().and_then(|s| s.parse().ok());
            let n = if flags & 5 == 1 {
                shifted.unwrap_or(base)
            } else {
                base
            };
            let key = code(n, flags)?;
            // Preserve text and remapped ASCII shortcuts (e.g. Dvorak).
            if let Key::Ctrl(c) | Key::CtrlShift(c) | Key::AltChar(c) = key
                && !c.is_ascii()
                && let Some(layout) = keys.next().and_then(|s| s.parse::<u8>().ok())
                && layout.is_ascii_graphic()
            {
                return code(layout.into(), flags);
            }
            Some(key)
        }
        b'~' => match first {
            "1" | "7" => code(57356, flags),
            "3" => code(57349, flags),
            "4" | "8" => code(57357, flags),
            "5" => Some(Key::PageUp),
            "6" => Some(Key::PageDown),
            "13" if flags == 1 => Some(Key::ShiftEnter),
            "21" => Some(Key::ToggleFullscreen),
            "27" => code(extra?.parse().ok()?, flags),
            _ => None,
        },
        _ => None,
    }
}

fn code(n: u32, mods: u32) -> Option<Key> {
    // Kitty reports distinct keypad codes even when the logical key is identical.
    let n = match n {
        57399..=57416 => u32::from(b"0123456789./*-+\r=,"[(n - 57399) as usize]),
        57417..=57424 => 57350 + (n - 57417),
        57426 => 57349,
        _ => n,
    };
    match n {
        13 | 10 if mods == 2 => Some(Key::AltEnter),
        13 if mods == 0 => Some(Key::Enter),
        10 | 13 if mods <= 1 => Some(Key::ShiftEnter),
        10 | 13 => None,
        9 if mods & 1 != 0 => Some(Key::ShiftTab),
        9 if mods == 0 => Some(Key::Tab),
        27 => Some(Key::Escape),
        8 | 127 | 57347 if mods & 6 != 0 => Some(Key::DeleteWordBack),
        8 | 127 | 57347 => Some(Key::Backspace),
        57373 => Some(Key::ToggleFullscreen),
        57349 if mods & 6 != 0 => Some(Key::DeleteWordForward),
        57349 => Some(Key::Delete),
        57350 if mods & 6 != 0 => Some(Key::WordLeft),
        57350 => Some(Key::Left),
        57351 if mods & 6 != 0 => Some(Key::WordRight),
        57351 => Some(Key::Right),
        57352 if mods & 2 != 0 => Some(Key::AltUp),
        57352 if mods & 4 != 0 => Some(Key::CtrlUp),
        57352 => Some(Key::Up),
        57353 if mods & 2 != 0 => Some(Key::AltDown),
        57353 if mods & 4 != 0 => Some(Key::CtrlDown),
        57353 => Some(Key::Down),
        57354 => Some(Key::PageUp),
        57355 => Some(Key::PageDown),
        57356 if mods & 4 != 0 => Some(Key::CtrlHome),
        57356 => Some(Key::Home),
        57357 if mods & 4 != 0 => Some(Key::CtrlEnd),
        57357 => Some(Key::End),
        1..=26 => Some(Key::Ctrl(char::from_u32(n + 96)?)),
        29 if mods == 0 => Some(Key::Ctrl(']')),
        31 if mods == 0 => Some(Key::Ctrl('-')),
        32.. if !(57344..=63743).contains(&n) => {
            let c = char::from_u32(n)?;
            if mods & 5 == 5 {
                Some(Key::CtrlShift(c.to_ascii_lowercase()))
            } else if mods & 4 != 0 {
                Some(Key::Ctrl(c.to_ascii_lowercase()))
            } else if mods & 2 != 0 {
                Some(Key::AltChar(c))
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

    pub fn has_pending_frame(&self) -> bool {
        self.immediate || self.stream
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_before_a_split_paste_does_not_release_the_payload() {
        let mut dec = Decoder::default();
        assert!(dec.feed(b"\x1b\x1b[").is_empty());
        assert!(dec.awaiting_escape());
        assert_eq!(dec.expire_escape(), [TermEvent::Key(Key::Escape)]);
        assert!(!dec.awaiting_escape());
        assert!(dec.expire_escape().is_empty());
        assert!(dec.feed(b"200~/quit\r").is_empty());
        assert_eq!(dec.feed(PASTE_END), [TermEvent::Paste("/quit\r".into())]);
    }

    #[test]
    fn delayed_paste_prefix_expires_as_literal_input() {
        for prefix in ["[", "[2", "[20", "[200"] {
            let mut dec = Decoder::default();
            assert!(dec.feed(b"\x1b").is_empty());
            assert_eq!(dec.expire_escape(), [TermEvent::Key(Key::Escape)]);
            assert!(dec.feed(prefix.as_bytes()).is_empty());
            assert!(dec.awaiting_escape());
            let literal = prefix
                .chars()
                .map(|c| TermEvent::Key(Key::Char(c)))
                .collect::<Vec<_>>();
            assert_eq!(dec.expire_escape(), literal);
            assert!(!dec.input_pending());
            assert_eq!(dec.feed(b"x"), [TermEvent::Key(Key::Char('x'))]);
        }
    }

    #[test]
    fn a_second_stall_does_not_release_paste_payload_as_keys() {
        let mut dec = Decoder::default();
        assert!(dec.feed(b"\x1b").is_empty());
        assert_eq!(dec.expire_escape(), [TermEvent::Key(Key::Escape)]);
        assert!(dec.feed(b"[").is_empty());
        assert_eq!(dec.expire_escape(), [TermEvent::Key(Key::Char('['))]);
        assert!(dec.escape_timeout().is_none());
        assert!(dec.may_contain_paste(b"200~x\r"));
        assert_eq!(
            dec.feed(b"200~x\r\x1b[201~"),
            [TermEvent::Paste("x\r".into())]
        );
    }

    #[test]
    fn super_arrows_use_visual_line_edges() {
        let mut dec = Decoder::default();
        for (seq, event) in [
            ("1;9D", TermEvent::Key(Key::Home)),
            ("1;9C", TermEvent::Key(Key::End)),
            ("1;9:2D", TermEvent::Repeat(Key::Home)),
            ("1;9:2C", TermEvent::Repeat(Key::End)),
            ("1;73D", TermEvent::Key(Key::Home)),
            ("1;137D", TermEvent::Key(Key::Home)),
            ("57350;9u", TermEvent::Key(Key::Home)),
            ("57351;9u", TermEvent::Key(Key::End)),
            ("57417;201u", TermEvent::Key(Key::Home)),
            ("57418;9u", TermEvent::Key(Key::End)),
        ] {
            assert_eq!(dec.feed(format!("\x1b[{seq}").as_bytes()), [event], "{seq}");
        }
    }

    #[test]
    fn other_super_keys_never_dispatch_text_or_shortcuts() {
        let mut dec = Decoder::default();
        for seq in [
            "97;9u",
            "99;9u",
            "1;10D",
            "57351;13u",
            "1;9A",
            "13;9u",
            "127;9u",
            "1;9Z",
            "5;9~",
            "6;9~",
            "21;9~",
            "1;9:3D",
            "1;25C",
        ] {
            assert_eq!(
                dec.feed(format!("\x1b[{seq}x").as_bytes()),
                [TermEvent::Key(Key::Char('x'))],
                "{seq}"
            );
        }
    }

    #[test]
    fn only_keyboard_csi_parameters_dispatch_navigation() {
        let mut dec = Decoder::default();
        for end in ['A', 'B', 'C', 'D', 'H', 'F', 'Z'] {
            for params in ["99", "?1", "2;5", ";3", "1;5;2", "1;+5"] {
                assert_eq!(
                    dec.feed(format!("\x1b[{params}{end}x").as_bytes()),
                    [TermEvent::Key(Key::Char('x'))]
                );
            }
        }
        assert_eq!(
            dec.feed(b"\x1b[A\x1b[1;5:2H\x1b[Z"),
            [
                TermEvent::Key(Key::Up),
                TermEvent::Repeat(Key::CtrlHome),
                TermEvent::Key(Key::ShiftTab)
            ]
        );
    }

    #[test]
    fn a_stalled_paste_requires_a_fresh_cancel_and_never_replays_payload() {
        let start = Instant::now();
        let later = start + Duration::from_secs(1);
        for key in [b"\x03".as_slice(), b"\x1b[99;5:1u", b"\x1b[27;5;99~"] {
            let mut dec = Decoder::default();
            assert!(
                dec.feed_at(b"\x1b[200~/quit\r\x03!!danger\r\x1b[20", start)
                    .is_empty()
            );
            assert!(!dec.stalled_paste(start));
            assert!(dec.stalled_paste(later));
            let events: Vec<_> = key.iter().flat_map(|b| dec.feed_at(&[*b], later)).collect();
            assert_eq!(events, [TermEvent::PasteAborted]);
            assert!(!dec.input_pending());
            assert_eq!(dec.feed_at(b"x", later), [TermEvent::Key(Key::Char('x'))]);
        }
    }

    #[test]
    fn stalled_payload_resuming_with_controls_is_still_quarantined() {
        let mut dec = Decoder::default();
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        for bytes in [b"\x03/quit\r".as_slice(), b"\x1b[99;5u!!danger\r", b"x\x03"] {
            assert!(dec.feed_at(PASTE_START, now).is_empty());
            assert!(dec.feed_at(bytes, later).is_empty());
            assert!(!dec.stalled_paste(later));
            assert_eq!(dec.feed_at(PASTE_END, later), [TermEvent::PasteAborted]);
        }
        assert!(dec.feed_at(b"\x1b[200~part", now).is_empty());
        assert_eq!(
            dec.feed_at(b" two\x1b[201~", later),
            [TermEvent::Paste("part two".into())]
        );
    }
}
