use std::ops::Range;

use crate::layout::{BreakPolicy, graphemes, lines};
pub use crate::layout::{glyph, printable_ascii, width};

pub fn margin(w: u16) -> u16 {
    u16::from(w >= 8)
}

pub fn content_width(w: u16) -> u16 {
    w - 2 * margin(w)
}

pub fn spans(s: &str, w: u16) -> impl Iterator<Item = Range<usize>> {
    lines(s, w, BreakPolicy::Literal).map(|line| line.range)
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
    for (i, g) in graphemes(s).rev() {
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
    for (i, g) in graphemes(&s[..r.end]) {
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
                let expected = graphemes(s).fold(0, |col, (_, g)| col + glyph(g, w, col).1);
                assert_eq!(width(s, w), expected);
            }
        }
    }
}
