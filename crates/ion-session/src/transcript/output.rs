/// Filters terminal escape sequences out of command output without changing captured bytes.
/// Keep one filter per byte stream so a sequence may span arbitrary read boundaries.
#[derive(Clone, Copy, Debug, Default)]
pub struct OutputText {
    state: State,
    len: usize,
}

#[derive(Clone, Copy, Debug, Default)]
enum State {
    #[default]
    Text,
    Escape,
    Intermediate,
    Csi,
    String {
        osc: bool,
    },
    StringEscape,
}

impl OutputText {
    pub const LOOKBEHIND: usize = 4096;

    pub fn keeps(&mut self, b: u8) -> bool {
        use State::*;
        if !matches!(self.state, Text) {
            // An unterminated escape must not eat the remainder of a build log.
            if self.len == Self::LOOKBEHIND || matches!(b, b'\r' | b'\n') {
                self.state = Text;
            } else {
                self.len += 1;
            }
        }
        if matches!(b, 0x18 | 0x1a) {
            self.state = Text;
            return false;
        }
        if b == 0x1b {
            self.state = if matches!(self.state, String { .. } | StringEscape) {
                StringEscape
            } else {
                self.len = 1;
                Escape
            };
            return false;
        }
        self.state = match self.state {
            Text => return matches!(b, b'\t' | b'\r' | b'\n' | 32..=126 | 128..=255),
            Escape | StringEscape => match b {
                b'[' => Csi,
                b']' => String { osc: true },
                b'P' | b'X' | b'^' | b'_' => String { osc: false },
                0x20..=0x2f => Intermediate,
                0x30..=0x7e => Text,
                _ => {
                    self.state = Text;
                    return self.keeps(b);
                }
            },
            Intermediate if (0x20..=0x2f).contains(&b) => Intermediate,
            Intermediate if (0x30..=0x7e).contains(&b) => Text,
            Csi if (0x20..=0x3f).contains(&b) => Csi,
            Csi if (0x40..=0x7e).contains(&b) => Text,
            String { osc: true } if b == 0x07 => Text,
            state @ String { .. } => state,
            Intermediate | Csi => {
                self.state = Text;
                return self.keeps(b);
            }
        };
        false
    }

    pub fn clean(bytes: &[u8]) -> String {
        Self::clean_after(bytes, 0)
    }

    /// Uses a prefix to recover the escape state at the start of a byte page.
    pub fn clean_after(bytes: &[u8], start: usize) -> String {
        let mut filter = Self::default();
        let bytes: Vec<_> = bytes
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(i, b)| (filter.keeps(b) && i >= start).then_some(b))
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_utf8_and_text_but_not_csi_osc_or_dcs() {
        let input = b"\x1b[31m\xe2\x98\x83\x1b[0m\t\x1b]8;;https://x\x1b\\link\x1b]8;;\x07\x1bPpayload\x1b\\\rnext\n";
        assert_eq!(OutputText::clean(input), "☃\tlink\rnext\n");
    }

    #[test]
    fn incomplete_escape_does_not_hide_the_next_line() {
        assert_eq!(OutputText::clean(b"plain\x1b[23\nnext"), "plain\nnext");
        assert_eq!(
            OutputText::clean(b"plain\x1b]unterminated\nnext"),
            "plain\nnext"
        );
    }

    #[test]
    fn prefix_resolves_a_sequence_crossing_the_output_page_boundary() {
        assert_eq!(
            OutputText::clean_after(b"previous\x1b[31mfirst\x1b[0m", 10),
            "first"
        );
    }
}
