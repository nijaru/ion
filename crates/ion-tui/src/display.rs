use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn margin(w: u16) -> u16 {
    u16::from(w >= 8)
}

pub fn content_width(w: u16) -> u16 {
    w - 2 * margin(w)
}

pub fn glyph(g: &str, w: u16, col: usize) -> (&str, usize) {
    if g == "\t" {
        let n = (4 - col % 4).min(usize::from(w).saturating_sub(col));
        return (&"    "[..n], n);
    }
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

/// A tab at the right edge must occupy cells on the next row instead
/// of being consumed as zero-width padding on this one.
pub fn wrap_cells(g: &str, w: u16, col: usize) -> usize {
    glyph(g, w, if col == usize::from(w) { 0 } else { col }).1
}

/// Spaces that allow a word break in both drafts and transcript prose.
pub fn wrap_space(g: &str) -> bool {
    g.chars()
        .all(|c| c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{2007}' | '\u{202f}'))
}

pub fn printable_ascii(s: &str) -> bool {
    s.is_ascii() && s.bytes().all(|b| (b' '..=b'~').contains(&b))
}

pub fn width(s: &str, w: u16) -> usize {
    // Framed transcript lines are commonly ASCII plus single-cell box glyphs.
    // Restrict the shortcut to ranges without combining or joiner behavior.
    if printable_ascii(s) {
        return s.len();
    }
    if let Some(n) = s.chars().try_fold(0usize, |n, c| match c {
        ' '..='~' | '\u{2500}'..='\u{259f}' => Some(n + 1),
        _ => None,
    }) {
        return n;
    }
    s.graphemes(true).fold(0, |col, g| col + glyph(g, w, col).1)
}

pub fn spans(s: &str, w: u16) -> impl Iterator<Item = Range<usize>> {
    let w = w.max(1);
    let mut col = 0;

    s.grapheme_indices(true)
        .filter_map(move |(i, g)| {
            if matches!(g, "\n" | "\r\n") {
                col = 0;
                return Some(i);
            }
            let n = wrap_cells(g, w, col);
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

/// Preserve both the provider namespace and the distinguishing model suffix.
pub fn clip_middle(s: &str, w: u16) -> String {
    if width(s, w) <= usize::from(w) || w < 4 {
        return clip(s, w);
    }
    let head = clip(s, w / 2 + 1);
    let head = head.trim_end_matches('…');
    format!("{head}{}", clip_left(s, w - width(head, w) as u16))
}

pub fn clip_left(s: &str, w: u16) -> String {
    if w == 0 {
        return String::new();
    }
    if width(s, w) <= usize::from(w) {
        return s.into();
    }
    let mut col = 1;
    let mut start = s.len();
    for (i, g) in s.grapheme_indices(true).rev() {
        // The suffix's tab stops move after elision, so budget their full width.
        let n = glyph(g, w.max(4), 0).1;
        if col + n > usize::from(w) {
            break;
        }
        col += n;
        start = i;
    }
    format!("…{}", &s[start..])
}

pub fn clip(s: &str, w: u16) -> String {
    if w == 0 {
        return String::new();
    }
    let Some(r) = spans(s, w).next() else {
        return String::new();
    };
    if r.end == s.len() {
        return s.into();
    }
    let mut col = 0;
    let mut end = 0;
    for (i, g) in s[..r.end].grapheme_indices(true) {
        col += glyph(g, w, col).1;
        if col >= usize::from(w) {
            break;
        }
        end = i + g.len();
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framed_width_matches_grapheme_measurement() {
        let framed: String = ('\u{2500}'..='\u{259f}').collect();
        for s in [
            "plain ASCII",
            framed.as_str(),
            "│ e\u{301} 👩🏽‍💻 ─",
            "│\t\r\n█",
        ] {
            for w in [0, 1, 2, 80] {
                let expected = s.graphemes(true).fold(0, |col, g| col + glyph(g, w, col).1);
                assert_eq!(width(s, w), expected);
            }
        }
    }
}
