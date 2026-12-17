use unicode_segmentation::UnicodeSegmentation;

use super::Composer;

impl Composer {
    pub(super) fn word_left(&self) -> usize {
        let line = &self.text[self.line_start()..self.caret];
        if line.is_empty() {
            return self.prev();
        }
        let trimmed = line.trim_end();
        let n = span(trimmed.split_word_bounds().rev(), true);
        self.snap(self.caret - (line.len() - trimmed.len() + n), false)
    }

    pub(super) fn word_right(&self) -> usize {
        let line = &self.text[self.caret..self.line_end()];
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
    let delimiter = |g: &&str| g.starts_with(|c: char| c.is_ascii_punctuation() && c != '_');
    let chars = first.graphemes(true);
    if backward {
        chars
            .rev()
            .take_while(|g| !delimiter(g))
            .map(str::len)
            .sum()
    } else {
        chars.take_while(|g| !delimiter(g)).map(str::len).sum()
    }
}
