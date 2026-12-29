use super::{ADD, DIM, REMOVE, Style};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Line {
    FileHeader,
    Hunk,
    Addition,
    Removal,
    Context,
    NoNewline,
    Other,
}

impl Line {
    pub(super) fn style(self) -> Style {
        match self {
            Self::Hunk | Self::NoNewline => DIM,
            Self::Addition => ADD,
            Self::Removal => REMOVE,
            _ => Style::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct Parser {
    remaining: Option<Counts>,
}

struct Counts {
    old: usize,
    new: usize,
}

impl Counts {
    fn parse(line: &str) -> Option<Self> {
        // An omitted count denotes one line, not an empty range.
        fn count(range: &str) -> Option<usize> {
            let (start, len) = range.split_once(',').unwrap_or((range, "1"));
            start.parse::<usize>().ok()?;
            len.parse().ok()
        }
        let (old, rest) = line.strip_prefix("@@ -")?.split_once(" +")?;
        let (new, _) = rest.split_once(" @@")?;
        Some(Self {
            old: count(old)?,
            new: count(new)?,
        })
    }
}

pub(super) fn multiple_files(text: &str) -> bool {
    let mut parser = Parser::default();
    text.lines()
        .filter(|line| parser.parse(line) == Line::FileHeader && line.starts_with("--- "))
        .nth(1)
        .is_some()
}

impl Parser {
    pub(super) fn parse(&mut self, line: &str) -> Line {
        if let Some(Counts { old, new }) = &mut self.remaining {
            // A marker belongs to the preceding line, even after both counts
            // reached zero. A header-looking line inside the counts is data.
            match line.as_bytes().first() {
                Some(b'\\') if line == r"\ No newline at end of file" => return Line::NoNewline,
                Some(b'-') if *old > 0 => {
                    *old -= 1;
                    return Line::Removal;
                }
                Some(b'+') if *new > 0 => {
                    *new -= 1;
                    return Line::Addition;
                }
                Some(b' ') if *old > 0 && *new > 0 => {
                    *old -= 1;
                    *new -= 1;
                    return Line::Context;
                }
                _ => {}
            }
        }
        // Resynchronize on a new hunk even if a preview cut off its predecessor.
        self.remaining = Counts::parse(line);
        if self.remaining.is_some() {
            Line::Hunk
        } else if line.starts_with("--- ") || line.starts_with("+++ ") {
            Line::FileHeader
        } else {
            Line::Other
        }
    }
}
