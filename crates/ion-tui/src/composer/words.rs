use unicode_segmentation::UnicodeSegmentation;

use super::Composer;

impl Composer {
    pub(super) fn word_left(&self) -> usize {
        // A folded block is a word boundary regardless of its hidden bytes.
        let start = self.line_start();
        let fold = self.neighbors(self.caret).0.filter(|f| f.raw.end >= start);
        let line = &self.text[fold.map_or(start, |f| f.raw.end)..self.caret];
        if let Some(fold) = fold
            && line.trim_end().is_empty()
        {
            return fold.raw.start;
        }
        if line.is_empty() {
            return self.prev();
        }
        let trimmed = line.trim_end();
        let n = span(trimmed.split_word_bounds().rev(), true);
        self.snap(self.caret - (line.len() - trimmed.len() + n), false)
    }

    pub(super) fn word_right(&self) -> usize {
        let end = self.line_end();
        let fold = self.neighbors(self.caret).1.filter(|f| f.raw.start <= end);
        let line = &self.text[self.caret..fold.map_or(end, |f| f.raw.start)];
        if let Some(fold) = fold
            && line.trim_start().is_empty()
        {
            return fold.raw.end;
        }
        if line.is_empty() {
            return self.next();
        }
        let trimmed = line.trim_start();
        let n = span(trimmed.split_word_bounds(), false);
        self.snap(
            self.boundary(self.caret + line.len() - trimmed.len() + n),
            true,
        )
    }
}

fn span<'a>(mut parts: impl Iterator<Item = &'a str>, backward: bool) -> usize {
    let Some(first) = parts.next() else { return 0 };
    let punctuation = |s: &str| {
        !s.chars()
            .any(|c| c.is_alphanumeric() || c == '_' || c.is_whitespace())
    };
    if punctuation(first) {
        return first.len()
            + parts
                .take_while(|s| punctuation(s))
                .map(str::len)
                .sum::<usize>();
    }
    // Unicode word segments can contain ASCII delimiters such as the dot in foo.rs.
    // A segment can also end in a delimiter (e.g. Hebrew + apostrophe).
    // Always consume the first grapheme, then others of the same kind.
    let chars = first.graphemes(true);
    if backward {
        run(chars.rev())
    } else {
        run(chars)
    }
}

fn run<'a>(mut chars: impl Iterator<Item = &'a str>) -> usize {
    let Some(head) = chars.next() else { return 0 };
    let delimiter = |g: &str| g.starts_with(|c: char| c.is_ascii_punctuation() && c != '_');
    let kind = delimiter(head);
    head.len()
        + chars
            .take_while(|g| delimiter(g) == kind)
            .map(str::len)
            .sum::<usize>()
}
