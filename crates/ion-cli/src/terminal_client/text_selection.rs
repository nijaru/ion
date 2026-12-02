//! Selection over the last successfully painted fullscreen transcript, not its source text.

use std::ops::{Range, RangeInclusive};

use ratatui::buffer::{Buffer, Cell, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

// A single grapheme can have arbitrarily many combining bytes. If a fitted row
// exceeds this budget, don't authorize selection from it by cutting a grapheme.
const BYTES_PER_COLUMN: usize = 256;
const MAX_FRAME_CELLS: usize = 200_000;
const MAX_FRAME_BYTES: usize = 1024 * 1024;

pub(super) struct Frame {
    size: (u16, u16),
    top: usize,
    epoch: u64,
    rows: Vec<Row>,
}

impl Frame {
    /// Capture only transcript rows, already laid out by the presenter. `top`
    /// is their first physical row (excluding leading layout padding). `epoch`
    /// identifies the source cut/scope, not an individual redraw; change it
    /// when identical display text no longer represents the same excerpt.
    pub(super) fn new(size: (u16, u16), top: usize, lines: &[Line<'_>], epoch: u64) -> Self {
        let mut frame = Self {
            size,
            top,
            epoch,
            rows: Vec::new(),
        };
        let (width, height) = size;
        if width == 0
            || top > usize::from(height)
            || lines.len() > usize::from(height) - top
            || usize::from(width) * lines.len() > MAX_FRAME_CELLS
        {
            return frame;
        }
        // Ion's display text is control-safe before painting. Do not recover
        // evidence from raw ANSI/OSC: Ratatui can drop the introducer and still
        // render its payload as ordinary characters. Reject that frame instead.
        let budget = usize::from(width) * BYTES_PER_COLUMN;
        let mut occupied = 0usize;
        if lines.iter().any(|line| {
            line.spans
                .iter()
                .try_fold(budget, |remaining, span| {
                    let len = span.content.len().max(1);
                    occupied = occupied.saturating_add(len);
                    (occupied <= MAX_FRAME_BYTES)
                        .then(|| remaining.checked_sub(len))
                        .flatten()
                })
                .is_none()
                || line
                    .spans
                    .iter()
                    .any(|span| span.content.chars().any(char::is_control))
        }) {
            return frame;
        }
        let area = Rect::new(0, 0, width, 1);
        let mut buffer = Buffer::empty(area);
        frame.rows = lines
            .iter()
            .map(|line| {
                buffer.reset();
                // Same widget and no-wrap settings as Screen's Surface::render_line.
                Paragraph::new(line.clone()).render(area, &mut buffer);
                Row::capture(&buffer, width)
            })
            .collect();
        frame
    }

    fn same_cut(&self, other: &Self) -> bool {
        self.size == other.size
            && self.top == other.top
            && self.epoch == other.epoch
            && self.rows.len() == other.rows.len()
            && self.rows.iter().zip(&other.rows).all(|(a, b)| {
                a.text == b.text
                    && a.glyphs
                        .iter()
                        .map(|glyph| (glyph.cell_end, glyph.byte_end))
                        .eq(b
                            .glyphs
                            .iter()
                            .map(|glyph| (glyph.cell_end, glyph.byte_end)))
            })
    }

    fn point(&self, row: u16, col: u16, clamp_rows: bool) -> Option<Point> {
        if row >= self.size.1 || col >= self.size.0 || self.rows.is_empty() {
            return None;
        }
        let row = usize::from(row);
        let row = if clamp_rows {
            row.saturating_sub(self.top).min(self.rows.len() - 1)
        } else {
            row.checked_sub(self.top)
                .filter(|row| *row < self.rows.len())?
        };
        Some(Point { row, col })
    }
}

struct Row {
    text: String,
    glyphs: Vec<Glyph>,
}

struct Glyph {
    cell_end: u16,
    byte_end: usize,
    style: Style,
}

impl Row {
    fn capture(buffer: &Buffer, width: u16) -> Self {
        // Like Screen::emit_buffer_row, keep internal and styled spaces but
        // not erased default padding. Paragraph leaves continuations default.
        let blank = Cell::default();
        let extent = buffer
            .content()
            .iter()
            .rposition(|cell| {
                cell.symbol() != blank.symbol()
                    || cell.fg != blank.fg
                    || cell.bg != blank.bg
                    || cell.modifier != blank.modifier
            })
            .map_or(0, |last| last + 1);
        let mut row = Self {
            text: String::new(),
            glyphs: Vec::new(),
        };
        let mut col = 0;
        while usize::from(col) < extent {
            let cell = &buffer[(col, 0)];
            // The parent glyph includes its continuation columns, which are
            // not independently emitted and don't add any text to copy.
            col = col.saturating_add(cell.cell_width().max(1)).min(width);
            row.text.push_str(cell.symbol());
            row.glyphs.push(Glyph {
                cell_end: col,
                byte_end: row.text.len(),
                style: cell.style(),
            });
        }
        row
    }

    fn byte_at(&self, index: usize) -> usize {
        if index == 0 {
            0
        } else {
            self.glyphs[index - 1].byte_end
        }
    }

    fn glyph_at(&self, col: u16) -> usize {
        self.glyphs.partition_point(|glyph| glyph.cell_end <= col)
    }

    fn highlight(&self, range: Range<usize>) -> Line<'static> {
        // Emit one span per painted glyph so Ratatui retains each grapheme
        // boundary, even across changes of style. Screen still groups cells
        // with identical styles when emitting them. The captured columns
        // already include any leading spaces painted for alignment.
        Line::from_iter(self.glyphs.iter().enumerate().map(|(index, glyph)| {
            let style = if range.contains(&index) {
                glyph.style.add_modifier(Modifier::REVERSED)
            } else {
                glyph.style
            };
            Span::styled(
                self.text[self.byte_at(index)..glyph.byte_end].to_owned(),
                style,
            )
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    row: usize,
    col: u16,
}

struct Gesture {
    anchor: Point,
    focus: Point,
    dragging: bool,
}

struct Bounds {
    start: Point,
    end: Point,
}

impl Bounds {
    fn rows(&self) -> RangeInclusive<usize> {
        self.start.row..=self.end.row
    }

    fn glyphs(&self, index: usize, row: &Row) -> Range<usize> {
        let start = if index == self.start.row {
            row.glyph_at(self.start.col)
        } else {
            0
        };
        let end = if index == self.end.row {
            (row.glyph_at(self.end.col) + 1).min(row.glyphs.len())
        } else {
            row.glyphs.len()
        };
        start..end
    }
}

#[derive(Default)]
pub(super) struct Selection {
    painted: Option<Frame>,
    gesture: Option<Gesture>,
}

impl Selection {
    /// Overlay a candidate only if it represents the same excerpt. Pass the
    /// full fullscreen row list used to make the candidate's transcript slice.
    /// Preparing does not make an unacknowledged paint available to input.
    pub(super) fn prepare(&self, frame: &Frame, rows: &mut [Line<'_>]) {
        let Some(bounds) = self.bounds() else { return };
        if rows.len() != usize::from(frame.size.1)
            || !self
                .painted
                .as_ref()
                .is_some_and(|painted| painted.same_cut(frame))
        {
            return;
        }
        for index in bounds.rows() {
            let row = &frame.rows[index];
            let glyphs = bounds.glyphs(index, row);
            if !glyphs.is_empty() {
                rows[frame.top + index] = row.highlight(glyphs);
            }
        }
    }

    /// Install the candidate only after the caller gets a successful paint receipt.
    pub(super) fn publish(&mut self, frame: Frame) {
        if !self
            .painted
            .as_ref()
            .is_some_and(|painted| painted.same_cut(&frame))
        {
            self.clear();
        }
        self.painted = Some(frame);
    }

    pub(super) fn clear(&mut self) {
        self.gesture = None;
    }

    pub(super) fn cancel_drag(&mut self) {
        if self
            .gesture
            .as_ref()
            .is_some_and(|gesture| gesture.dragging)
        {
            self.clear();
        }
    }

    /// Drop paint authority when leaving or losing the viewport, independently
    /// of when the next paint succeeds. `clear` alone keeps the last painted frame.
    pub(super) fn invalidate(&mut self) {
        *self = Self::default();
    }

    /// Start only in the painted transcript region. Replaces any old selection.
    pub(super) fn press(&mut self, row: u16, col: u16) -> bool {
        self.gesture = self
            .painted
            .as_ref()
            .and_then(|frame| frame.point(row, col, false))
            .map(|point| Gesture {
                anchor: point,
                focus: point,
                dragging: true,
            });
        self.gesture.is_some()
    }

    /// Move an active drag. Inside the viewport, positions above/below the
    /// transcript clamp to its first/last row. Positions outside the viewport
    /// are not accepted. The caller decides where transcript input is routed.
    pub(super) fn drag(&mut self, row: u16, col: u16) -> bool {
        let Some(gesture) = self.gesture.as_mut().filter(|gesture| gesture.dragging) else {
            return false;
        };
        let Some(point) = self
            .painted
            .as_ref()
            .and_then(|frame| frame.point(row, col, true))
        else {
            return false;
        };
        gesture.focus = point;
        true
    }

    /// Finish a press; optionally return the text for copy-on-release. The
    /// completed selection stays visible and is also available for explicit copy.
    pub(super) fn release(&mut self, row: u16, col: u16) -> Option<String> {
        self.gesture.as_ref().filter(|gesture| gesture.dragging)?;
        if !self.drag(row, col) {
            self.clear();
            return None;
        }
        self.gesture.as_mut()?.dragging = false;
        self.selected_text()
    }

    pub(super) fn selected_text(&self) -> Option<String> {
        let bounds = self.bounds()?;
        let frame = self.painted.as_ref()?;
        let mut text = String::new();
        for index in bounds.rows() {
            if index != bounds.start.row {
                text.push('\n');
            }
            let row = &frame.rows[index];
            let glyphs = bounds.glyphs(index, row);
            text.push_str(row.text[row.byte_at(glyphs.start)..row.byte_at(glyphs.end)].trim_end());
        }
        (!text.is_empty()).then_some(text)
    }

    fn bounds(&self) -> Option<Bounds> {
        let Gesture { anchor, focus, .. } = *self.gesture.as_ref()?;
        (anchor != focus).then(|| Bounds {
            start: anchor.min(focus),
            end: anchor.max(focus),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn visible_rows_copy_in_both_directions_with_pi_row_breaks_and_trimming() {
        let styled = Style::default().bg(Color::Blue);
        let rows = [
            Line::styled("alpha  ", styled),
            Line::default(),
            Line::raw("beta"),
        ];
        let mut selection = Selection::default();
        selection.publish(Frame::new((12, 5), 1, &rows, 0));
        for (start, end) in [((1, 1), (3, 2)), ((3, 2), (1, 1))] {
            assert!(selection.press(start.0, start.1));
            assert!(selection.drag(end.0, end.1));
            assert_eq!(selection.selected_text().as_deref(), Some("lpha\n\nbet"));
            selection.publish(Frame::new((12, 5), 1, &rows, 0));
            assert_eq!(
                selection.release(end.0, end.1).as_deref(),
                Some("lpha\n\nbet")
            );
            assert_eq!(selection.selected_text().as_deref(), Some("lpha\n\nbet"));
            assert!(!selection.drag(1, 0));
            assert_eq!(selection.release(1, 0), None);
        }
    }

    #[test]
    fn highlight_uses_the_candidate_styles_only_on_selected_cells() {
        let bold = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        let plain = Style::default().remove_modifier(Modifier::REVERSED);
        let mut rows = [
            Line::default(),
            Line::from(vec![Span::styled("al", bold), Span::styled("pha", plain)]),
            Line::raw("composer"),
        ];
        let mut selection = Selection::default();
        selection.publish(Frame::new((10, 3), 1, &rows[1..2], 1));
        assert!(selection.press(1, 1));
        assert_eq!(selection.release(1, 3).as_deref(), Some("lph"));

        let green = Style::default().bg(Color::Green);
        rows[1].style = green;
        let candidate = Frame::new((10, 3), 1, &rows[1..2], 1);
        selection.prepare(&candidate, &mut rows);
        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(rows[1].clone()).render(area, &mut buffer);
        assert_eq!(rows[0], Line::default());
        assert_eq!(rows[1].to_string(), "alpha");
        assert_eq!(rows[2], Line::raw("composer"));
        for col in 0..5 {
            let cell = &buffer[(col, 0)];
            assert_eq!(cell.bg, Color::Green);
            assert_eq!(cell.fg, if col < 2 { Color::Red } else { Color::Reset });
            assert_eq!(cell.modifier.contains(Modifier::BOLD), col < 2);
            assert_eq!(
                cell.modifier.contains(Modifier::REVERSED),
                (1..=3).contains(&col)
            );
        }
        selection.publish(candidate);
        assert_eq!(selection.selected_text().as_deref(), Some("lph"));
    }

    #[test]
    fn changed_cut_is_not_highlighted_and_cancels_on_publish() {
        let rows = [Line::raw("abc")];
        for (size, top, text, epoch) in [
            ((11, 4), 1, "abc", 1),
            ((10, 5), 1, "abc", 1),
            ((10, 4), 2, "abc", 1),
            ((10, 4), 1, "abx", 1),
            ((10, 4), 1, "abc", 2),
        ] {
            let mut selection = Selection::default();
            selection.publish(Frame::new((10, 4), 1, &rows, 1));
            assert!(selection.press(1, 0));
            assert!(selection.drag(1, 1));
            let mut candidate_rows = vec![Line::default(); usize::from(size.1)];
            candidate_rows[top] = Line::raw(text);
            let candidate = Frame::new(size, top, &candidate_rows[top..top + 1], epoch);
            selection.prepare(&candidate, &mut candidate_rows);
            assert_eq!(candidate_rows[top], Line::raw(text));
            assert_eq!(
                selection.selected_text().as_deref(),
                Some("ab"),
                "not published yet"
            );
            selection.publish(candidate);
            assert_eq!(selection.selected_text(), None);
            assert_eq!(
                selection.release(1, 1),
                None,
                "no stale drag after publication"
            );
        }
    }

    #[test]
    fn only_a_painted_transcript_press_can_authorize_copy() {
        let mut selection = Selection::default();
        let mut rows = [
            Line::default(),
            Line::raw("answer"),
            Line::raw("draft"),
            Line::raw("footer"),
        ];
        let frame = Frame::new((8, 4), 1, &rows[1..2], 0);
        selection.prepare(&frame, &mut rows);
        assert!(!selection.press(1, 0), "prepared, not painted");
        selection.publish(frame);
        for (row, col) in [(0, 0), (2, 0), (3, 0), (4, 0), (1, 8)] {
            assert!(!selection.press(row, col));
            assert!(!selection.drag(1, 1));
            assert_eq!(selection.release(1, 2), None);
        }
        assert!(selection.press(1, 0));
        assert_eq!(
            selection.release(3, 7).as_deref(),
            Some("answer"),
            "footer drag clamps to transcript"
        );
        assert!(selection.press(1, 3));
        assert!(selection.drag(1, 3));
        assert_eq!(selection.release(1, 3), None, "zero-motion click");
        assert!(selection.press(1, 6));
        assert_eq!(selection.release(1, 7), None, "no implicit right padding");
        assert!(selection.press(1, 2));
        assert_eq!(selection.release(4, 0), None, "invalid viewport coordinate");
        assert!(selection.press(1, 0));
        selection.clear();
        assert!(selection.press(1, 0));
        selection.invalidate();
        assert!(!selection.press(1, 0));
    }

    #[test]
    fn both_ends_snap_to_painted_graphemes_and_wide_continuations() {
        let mut rows = Vec::new();
        crate::display_text::push_styled(
            &mut rows,
            "",
            "",
            Line::from(vec![Span::raw("A界👩‍💻e"), Span::raw("\u{301}Z")]),
            20,
        );
        let mut selection = Selection::default();
        selection.publish(Frame::new((20, 2), 0, &rows, 0));
        for (start, end, text) in [
            (2, 3, "界👩‍💻"),
            (4, 1, "界👩‍💻"),
            (5, 6, "e\u{301}Z"),
            (2, 1, "界"),
        ] {
            assert!(selection.press(0, start));
            assert_eq!(selection.release(0, end).as_deref(), Some(text));
        }
        selection.publish(Frame::new((4, 2), 0, &[Line::raw("aｶﾞb")], 0));
        assert!(selection.press(0, 2));
        assert_eq!(selection.release(0, 3).as_deref(), Some("ｶﾞb"));
    }

    #[test]
    fn copies_only_fitted_cells_and_rejects_raw_controls_or_unbounded_rows() {
        let mut selection = Selection::default();
        selection.publish(Frame::new((2, 1), 0, &[Line::raw("A界tail")], 0));
        assert!(selection.press(0, 0));
        assert_eq!(selection.release(0, 1).as_deref(), Some("A"));
        selection.publish(Frame::new((2, 1), 0, &[Line::raw("A界new tail")], 0));
        assert_eq!(selection.selected_text().as_deref(), Some("A"));

        for raw in [
            "\x1b[1mred\x1b[0m",
            "\x1b]8;;https://example.test\x07link",
            "a\u{9b}1mb",
        ] {
            selection.publish(Frame::new((20, 1), 0, &[Line::raw(raw)], 0));
            assert!(!selection.press(0, 0));
            assert_eq!(selection.selected_text(), None);
        }
        let displayed = crate::display_text::diagnostic("a\x1bb\t!");
        selection.publish(Frame::new((10, 1), 0, &[Line::raw(displayed)], 0));
        assert!(selection.press(0, 0));
        assert_eq!(selection.release(0, 7).as_deref(), Some("a�b    !"));

        let oversized = format!("e{}", "\u{301}".repeat(2 * BYTES_PER_COLUMN));
        selection.publish(Frame::new((2, 1), 0, &[Line::raw(oversized)], 0));
        assert!(!selection.press(0, 0));
    }
}
