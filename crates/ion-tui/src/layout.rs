//! Cell geometry over source bytes. Only rendering substitutes display glyphs.
use std::ops::Range;

use unicode_linebreak::{BreakClass, break_property, linebreaks};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BreakPolicy {
    /// Prefer word boundaries and consume inter-word ASCII padding.
    Prose,
    /// Fill cells without losing indentation or trailing whitespace.
    Literal,
    /// Prefer word boundaries but retain every editable separator.
    Editable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisualLine {
    pub range: Range<usize>,
    /// Includes elided spaces and the hard break, neither of which is painted.
    pub consumed_to: usize,
    /// A final newline (or a hanging editable space) leaves a caret row at EOF.
    pub continues: bool,
}

pub fn graphemes(s: &str) -> impl DoubleEndedIterator<Item = (usize, &str)> {
    s.grapheme_indices(true)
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
    graphemes(s).fold(0, |col, (_, g)| col + glyph(g, w, col).1)
}

pub fn lines(text: &str, w: u16, policy: BreakPolicy) -> impl Iterator<Item = VisualLine> {
    let mut start = Some(0);
    std::iter::from_fn(move || {
        let row = line(text, start?, w, policy);
        start = row.continues.then_some(row.consumed_to);
        Some(row)
    })
}

/// Resume at a grapheme boundary, without scanning an unbounded suffix for
/// the next break (important for long URLs and paged prompt checkpoints).
pub fn line(text: &str, start: usize, w: u16, policy: BreakPolicy) -> VisualLine {
    let s = &text[start..];
    let w = w.max(1);
    let mut col = 0;
    for (i, g) in graphemes(s) {
        if matches!(g, "\n" | "\r\n") {
            return VisualLine {
                range: start..start + i,
                consumed_to: start + i + g.len(),
                continues: true,
            };
        }
        // At the right edge measure a tab at the *next* stop, not as zero cells.
        col += glyph(g, w, if col == usize::from(w) { 0 } else { col }).1;
        if col <= usize::from(w) {
            continue;
        }
        let (end, used) = split(s, i, g, policy);
        let rest = &s[used..];
        let newline = if rest.starts_with("\r\n") {
            2
        } else {
            usize::from(rest.starts_with('\n'))
        };
        return VisualLine {
            range: start..start + end,
            consumed_to: start + used + newline,
            continues: !rest.is_empty() || policy == BreakPolicy::Editable,
        };
    }
    VisualLine {
        range: start..text.len(),
        consumed_to: text.len(),
        continues: false,
    }
}

// A Unicode Prepend character can share a cluster with an ASCII space.
// Trimming scalars could leave half a cluster at the end of the line.
fn unpadded_len(s: &str) -> usize {
    if !s.ends_with(' ') {
        return s.len();
    }
    s.len() - graphemes(s).rev().take_while(|(_, g)| *g == " ").count()
}

fn split(s: &str, overflow: usize, g: &str, policy: BreakPolicy) -> (usize, usize) {
    if policy == BreakPolicy::Literal {
        return (overflow, overflow);
    }
    let fits = &s[..overflow];
    let indent = fits.len() - fits.trim_start().len();
    if g == " " && indent < overflow {
        if policy == BreakPolicy::Editable {
            return (overflow + 1, overflow + 1);
        }
        let end = unpadded_len(fits);
        let used = graphemes(&s[overflow..])
            .take_while(|(_, g)| *g == " ")
            .count();
        return (end, overflow + used);
    }
    if policy == BreakPolicy::Editable
        && g.chars()
            .all(|c| c.is_whitespace() && break_property(c as u32) != BreakClass::NonBreakingGlue)
    {
        return (overflow, overflow);
    }
    // Include the first overflowing cluster as lookahead. The synthetic
    // mandatory break at the end of the probe is never a candidate.
    let probe = &s[..overflow + g.len()];
    let mut allowed = linebreaks(probe).map(|(at, _)| at).peekable();
    let mut end = overflow;
    for (at, _) in graphemes(probe) {
        while allowed.next_if(|&i| i < at).is_some() {}
        if at > indent && allowed.peek() == Some(&at) {
            end = at;
        }
    }
    let visible = if policy == BreakPolicy::Prose && end > indent {
        unpadded_len(&s[..end])
    } else {
        end
    };
    (visible, end)
}

#[cfg(test)]
mod tests {
    use super::{BreakPolicy::*, *};

    #[test]
    fn sources_are_partitioned_at_graphemes_even_on_emergency_breaks() {
        for s in [
            "a\t\txy\r\n\n",
            "   one    two   ",
            "你好，世界。",
            "a\u{a0}bc",
            "x\u{600}   abc",
            "e\u{301} 👩🏽‍💻\x1b",
            "https://example.org/abcdefghijklmnopqrstuvwxyz?q=long-token",
        ] {
            for w in 1..=20 {
                for policy in [Literal, Editable, Prose] {
                    let mut start = 0;
                    for line in lines(s, w, policy) {
                        assert_eq!(line.range.start, start);
                        let end = line.range.end;
                        let gap = &s[end..line.consumed_to];
                        assert!(
                            matches!(gap, "" | "\r\n" | "\n")
                                || policy == Prose && gap.trim().is_empty()
                        );
                        for at in [end, line.consumed_to] {
                            assert!(at == s.len() || graphemes(s).any(|(i, _)| i == at));
                        }
                        assert!(!line.continues || line.consumed_to > start);
                        assert!(
                            width(&s[line.range], w)
                                <= usize::from(w) + usize::from(policy == Editable)
                        );
                        start = line.consumed_to;
                    }
                    assert_eq!(start, s.len());
                }
            }
        }
    }

    #[test]
    fn preferred_breaks_and_substitution() {
        assert_eq!(line("你好，世界", 0, 4, Prose).range, 0..3);
        assert_eq!(line("a b\u{a0}c", 0, 4, Prose).range, 0..1);
        assert_eq!(line("a b\u{a0}c", 0, 3, Editable).range, 0..2);
        assert_eq!(line("one   two", 0, 4, Prose).consumed_to, 6);
        assert_eq!(line("one   two", 0, 4, Editable).range, 0..5);
        assert_eq!(glyph("\x1b", 8, 0), ("�", 1));
        assert_eq!(glyph("\t", 8, 2), ("  ", 2));
    }
}
