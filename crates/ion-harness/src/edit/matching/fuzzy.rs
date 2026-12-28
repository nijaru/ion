// Only fold spaces and punctuation. Compatibility normalization also
// conflates distinct identifiers, numbers and mathematical expressions.
pub(super) fn fold(c: char) -> char {
    match c {
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        c => c,
    }
}

// Record only changes to byte offsets; each folded character still maps
// to exactly one original character, and matches end on UTF-8 boundaries.
pub(super) struct Map(Vec<(usize, usize)>);

impl Map {
    pub(super) fn new(src: &str) -> Self {
        let mut offsets = Vec::new();
        let mut removed = 0;
        for (i, c) in src.char_indices() {
            let width = fold(c).len_utf8();
            if width != c.len_utf8() {
                let end = i - removed + width;
                removed += c.len_utf8() - width;
                offsets.push((end, removed));
            }
        }
        Self(offsets)
    }

    pub(super) fn at(&self, at: usize) -> usize {
        let n = self.0.partition_point(|&(end, _)| end <= at);
        at + self.0[..n].last().map_or(0, |&(_, removed)| removed)
    }
}
