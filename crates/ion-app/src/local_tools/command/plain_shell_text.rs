//! Plain text for the model view of a manual shell, not a terminal parser.

#[derive(Default)]
pub(super) struct PlainShellText {
    control: Control,
    // Only an incomplete scalar survives a pipe read (at most three bytes).
    utf8: Vec<u8>,
}

#[derive(Default)]
enum Control {
    #[default]
    Ground,
    Escape,
    Intermediate,
    Csi,
    String {
        osc: bool,
    },
}

impl PlainShellText {
    pub(super) fn append(&mut self, bytes: &[u8], text: &mut String) {
        if self.utf8.is_empty() {
            self.decode(bytes, text);
        } else {
            let mut joined = std::mem::take(&mut self.utf8);
            joined.extend_from_slice(bytes);
            self.decode(&joined, text);
        }
    }

    pub(super) fn finish(&mut self, text: &mut String) {
        if !self.utf8.is_empty() {
            self.push('�', text);
            self.utf8.clear();
        }
    }

    fn decode(&mut self, bytes: &[u8], text: &mut String) {
        let mut chunks = bytes.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            for ch in chunk.valid().chars() {
                self.push(ch, text);
            }
            let invalid = chunk.invalid();
            if invalid.is_empty() {
                continue;
            }
            if chunks.peek().is_none()
                && std::str::from_utf8(invalid).is_err_and(|err| err.error_len().is_none())
            {
                self.utf8.extend_from_slice(invalid);
            } else {
                self.push('�', text);
            }
        }
    }

    fn push(&mut self, ch: char, text: &mut String) {
        use Control::{Csi, Escape, Ground, Intermediate, String as ControlString};

        // These start, end or cancel sequences even if the previous one
        // was incomplete. A control string never buffers its payload.
        self.control = match ch {
            '\x1b' => Escape,
            '\u{9b}' => Csi,
            '\u{9d}' => ControlString { osc: true },
            '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => ControlString { osc: false },
            '\x18' | '\x1a' | '\u{9c}' => Ground,
            _ => match self.control {
                Ground => {
                    if matches!(ch, '\n' | '\t')
                        || (!ch.is_control() && !matches!(ch, '\u{fff9}'..='\u{fffb}'))
                    {
                        text.push(ch);
                    }
                    Ground
                }
                Escape => match ch {
                    '[' => Csi,
                    ']' => ControlString { osc: true },
                    'P' | 'X' | '^' | '_' => ControlString { osc: false },
                    '\x20'..='\x2f' => Intermediate,
                    '\x30'..='\x7e' => Ground,
                    _ => Escape,
                },
                Intermediate if matches!(ch, '\x30'..='\x7e') => Ground,
                Csi if matches!(ch, '\x40'..='\x7e') => Ground,
                ControlString { osc: true } if ch == '\x07' => Ground,
                _ => return,
            },
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_plain_text_across_every_split() {
        let wire = "\x1b[<35;59;1M\x1b=123\t\x1b[31;1m🦀\x1b[0m\r\n\x1b]8;;link\x1b\\text\x1b]8;;\x07\u{9b}32mgreen\x1b[0m\x00\u{fff9}\x1b[?12";
        for offset in 0..=wire.len() {
            let mut decoder = PlainShellText::default();
            let mut text = String::new();
            let (before, after) = wire.as_bytes().split_at(offset);
            decoder.append(before, &mut text);
            for byte in after {
                decoder.append(&[*byte], &mut text);
            }
            decoder.finish(&mut text);
            assert_eq!(text, "123\t🦀\ntextgreen", "split at byte {offset}");
        }
    }

    #[test]
    fn drops_escape_payload_without_buffering_and_recovers_invalid_utf8() {
        let mut decoder = PlainShellText::default();
        let mut text = String::new();
        decoder.append(b"start\x1b]", &mut text);
        for _ in 0..128 {
            decoder.append(&[b'x'; 8192], &mut text);
        }
        assert!(decoder.utf8.is_empty());
        decoder.append(b"\x07\xf0", &mut text);
        decoder.append(b"!\xf0\x9f", &mut text);
        decoder.finish(&mut text);
        assert_eq!(text, "start�!�");
    }
}
