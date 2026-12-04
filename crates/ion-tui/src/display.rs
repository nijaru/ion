use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(crate) fn glyph(g: &str, w: u16) -> (&str, usize) {
    let n = g.width();
    if n > usize::from(w).min(usize::from(u8::MAX))
        || g.len() > 256
        || g.chars().any(char::is_control)
    {
        ("�", 1)
    } else {
        (g, n)
    }
}

pub(crate) fn width(s: &str, w: u16) -> usize {
    s.graphemes(true).map(|g| glyph(g, w).1).sum()
}

pub(crate) fn spans(s: &str, w: u16) -> impl Iterator<Item = Range<usize>> {
    let w = w.max(1);
    let mut col = 0;

    s.grapheme_indices(true)
        .filter_map(move |(i, g)| {
            if matches!(g, "\n" | "\r\n") {
                col = 0;
                return Some(i);
            }
            let n = glyph(g, w).1;
            if col != 0 && col + n > usize::from(w) {
                col = n;
                return Some(i);
            }
            col += n;
            None
        })
        .chain(std::iter::once(s.len()))
        .scan(0, move |next, r| {
            let r = *next..r;
            *next = if s[r.end..].starts_with("\r\n") {
                r.end + 2
            } else if s[r.end..].starts_with('\n') {
                r.end + 1
            } else {
                r.end
            };
            Some(r)
        })
}
