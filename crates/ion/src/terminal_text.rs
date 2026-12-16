#[derive(Default)]
pub(crate) enum Filter {
    #[default]
    Text,
    Escape,
    Intermediate,
    Csi,
    String {
        osc: bool,
        escape: bool,
    },
}

impl Filter {
    pub(crate) fn strip(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match self {
                Self::Text => match c {
                    '\x1b' => *self = Self::Escape,
                    '\u{9b}' => *self = Self::Csi,
                    '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
                        *self = Self::String {
                            osc: c == '\u{9d}',
                            escape: false,
                        };
                    }
                    '\n' | '\t' => out.push(c),
                    c if !c.is_control() => out.push(c),
                    _ => {}
                },
                Self::Escape => match c {
                    '[' => *self = Self::Csi,
                    ']' | 'P' | 'X' | '^' | '_' => {
                        *self = Self::String {
                            osc: c == ']',
                            escape: false,
                        }
                    }
                    '\x20'..='\x2f' => *self = Self::Intermediate,
                    '\x1b' => {}
                    _ => *self = Self::Text,
                },
                Self::Intermediate | Self::Csi => match c {
                    '\x1b' => *self = Self::Escape,
                    '\x18' | '\x1a' | '\x40'..='\x7e' => *self = Self::Text,
                    _ => {}
                },
                Self::String { osc, escape } => {
                    if c == '\u{9c}' || (*osc && c == '\x07') || (*escape && c == '\\') {
                        *self = Self::Text;
                    } else {
                        *escape = c == '\x1b';
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_split_osc_and_csi_including_c1_forms() {
        let mut filter = Filter::default();
        assert_eq!(filter.strip("α\x1b]52;c;"), "α");
        assert_eq!(filter.strip("AAAA\x1b"), "");
        assert_eq!(filter.strip("\\β\x1b[38;"), "β");
        assert_eq!(
            filter.strip("5;2m✓\u{9d}title\u{9c}\u{9b}1A\t\r\x07\n"),
            "✓\t\n"
        );
    }
}
