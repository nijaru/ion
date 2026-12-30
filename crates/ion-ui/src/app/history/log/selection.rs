use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::{Pointer, Span, Style, display::glyph, view::Rows};

use super::{Log, Page};

pub(super) struct Selection {
    anchor: Range<usize>,
    anchor_x: u16,
    focus: Option<Range<usize>>,
    dragging: bool,
}

impl Selection {
    pub fn range(&self) -> Option<Range<usize>> {
        let focus = self.focus.as_ref()?;
        Some(self.anchor.start.min(focus.start)..self.anchor.end.max(focus.end))
    }
}

impl Log {
    // The cleaned text is immutable for a given artifact and block. Together
    // with the frame size, the first physical row fixes its cell-to-byte map.
    pub(in crate::app) fn source(&self) -> Option<(&super::Request, usize)> {
        matches!(self.page, Page::Text { .. }).then_some((&self.req, self.top))
    }

    pub(in crate::app) fn pointer(
        &mut self,
        kind: Pointer,
        x: u16,
        y: u16,
        (w, h): (u16, u16),
    ) -> bool {
        let Page::Text {
            text,
            w: painted,
            rows,
        } = &self.page
        else {
            return false;
        };
        if h < 3 || *painted != w || rows.rows.is_empty() {
            self.selection = None;
            return false;
        }
        let at = y.clamp(1, h - 2);
        let row = self.top + usize::from(at - 1);
        if kind == Pointer::Down {
            self.feedback = None;
            self.selection = if x >= w || y != at || row >= rows.rows.len() {
                None
            } else {
                Some(Selection {
                    anchor: cell(text, rows, row, x, w),
                    anchor_x: x,
                    focus: None,
                    dragging: true,
                })
            };
            return true;
        }
        let Some(s) = self.selection.as_mut().filter(|s| s.dragging) else {
            return false;
        };
        let focus = if row < rows.rows.len() {
            cell(text, rows, row, x, w)
        } else {
            text.len()..text.len()
        };
        // Both columns of a wide glyph map to the same byte range.
        s.focus = (focus != s.anchor || x != s.anchor_x && !focus.is_empty()).then_some(focus);
        if kind == Pointer::Up {
            s.dragging = false;
            if let Some(r) = s.range() {
                let text: String = text[r]
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .collect();
                if !text.is_empty() {
                    self.copy = Some(text);
                }
            } else {
                self.selection = None;
            }
        }
        true
    }
}

fn line(text: &str, rows: &Rows, i: usize) -> Range<usize> {
    let start = rows.starts[i];
    let end = rows.starts.get(i + 1).copied().unwrap_or(text.len());
    let end = start + text[start..end].trim_end_matches(['\n', '\r']).len();
    start..end
}

fn cell(text: &str, rows: &Rows, i: usize, x: u16, w: u16) -> Range<usize> {
    let r = line(text, rows, i);
    let mut col = 0;
    for (off, g) in text[r.clone()].grapheme_indices(true) {
        col += glyph(g, w, col).1;
        if usize::from(x) < col {
            return r.start + off..r.start + off + g.len();
        }
    }
    r.end..r.end
}

pub(super) fn highlight(
    text: &str,
    rows: &Rows,
    i: usize,
    sel: &Range<usize>,
) -> Option<[Span; 3]> {
    let r = line(text, rows, i);
    let start = r.start.max(sel.start);
    let end = r.end.min(sel.end);
    (start < end).then(|| {
        [
            Span::new(&text[r.start..start], Style::default()),
            Span::new(
                &text[start..end],
                Style {
                    reverse: true,
                    ..Style::default()
                },
            ),
            Span::new(&text[end..r.end], Style::default()),
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::Row;

    #[test]
    fn selection_counts_terminal_columns_without_splitting_wide_characters() {
        let text = "a\t🦀b\nnext";
        let mut rows = Rows::default();
        let row = Row::default();
        rows.literal(text, Style::default(), &row, &row, 7, 0);
        assert_eq!(&text[cell(text, &rows, 0, 5, 7)], "🦀");
        assert_eq!(&text[cell(text, &rows, 1, 1, 7)], "e");
        let spans = highlight(text, &rows, 0, &(2..6)).unwrap();
        assert_eq!(spans[1].text, "🦀");
        assert!(spans[1].style.reverse);
    }
}
