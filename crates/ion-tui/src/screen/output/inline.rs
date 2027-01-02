use std::io::{self, Write};

#[cfg(test)]
use crate::Style;

use super::{
    super::{Span, geometry, glyphs, padded_width},
    Dock, Phase, ROW_BYTES, ShadowDiff, Surface, WriteStatus, attributes, position,
};

mod transaction;
use transaction::Layout;
pub(super) use transaction::Transaction;

/// Native units have no positioning or repeated decoration at soft wraps.
#[derive(Clone, Copy, Debug)]
pub enum PublicationUnit<'a> {
    Prose(&'a [Span]),
    /// Each span is one literal source line, with a single leading marker.
    Prompt(&'a [Span]),
    Fixed(&'a [Span]),
}

impl PublicationUnit<'_> {
    pub const PROMPT_MARKER: &str = "┃ ";
    pub const MAX_PROMPT_LINES: usize = super::ROWS as usize;

    pub fn eligible(spans: &[Span]) -> bool {
        spans.iter().any(|s| !s.text.is_empty()) && Self::printable(spans)
    }

    fn printable(spans: &[Span]) -> bool {
        spans.iter().all(|s| {
            crate::layout::printable_ascii(&s.text)
                && s.style.surface == crate::style::Surface::Plain
                && s.style.bg.is_none()
                && !s.style.reverse
        })
    }
}

/// A change of height within a fixed viewport. Frame rows are bottom
/// aligned: the suffix keeps its indices and the prefix moves as a unit.
#[derive(Default)]
pub(super) struct Splice {
    old_top: u16,
    new_top: u16,
    prefix: u16,
}

impl Splice {
    pub(super) fn previous(&self, y: u16) -> Option<u16> {
        let offset = y - self.new_top;
        if offset < self.prefix {
            Some(self.old_top + offset)
        } else {
            (y >= self.old_top + self.prefix).then_some(y)
        }
    }
}

// ED from home saves the whole viewport to scrollback in tmux, including
// unsent input. Delete lines instead when we might be on the first row.
// DL stops at the bottom margin and leaves the cursor at column zero.
fn erase_tail(buf: &mut Vec<u8>, top: Option<u16>, height: u16) -> io::Result<()> {
    if top.is_some_and(|y| y > 0) {
        buf.extend_from_slice(b"\x1b[J");
    } else {
        write!(buf, "\x1b[{}M", height.max(1))?;
    }
    Ok(())
}

impl<W: Write> ShadowDiff<W> {
    pub fn inline_mark(&self) -> super::InlineMark {
        self.inline_mark
    }

    /// Return a still-visible suffix to the dock. The next dock paint or
    /// publication erases it with the same positioning rules as a growing
    /// draft. Never move above our own rows or guess after terminal reflow.
    pub fn reclaim_inline(&mut self, mark: super::InlineMark) -> bool {
        self.reclaim_visible(mark, 0).is_some()
    }

    /// Reclaim a suffix starting in a block of `block_rows` staged lines.
    /// The caller may replace the block's visible and unpublished rows,
    /// never the part in scrollback.
    /// Return the number of rows already past the top of the primary screen.
    pub fn reclaim_visible(
        &mut self,
        mut mark: super::InlineMark,
        block_rows: usize,
    ) -> Option<usize> {
        let (Surface::Inline(_), Some(dock)) = (self.surface, self.dock.as_ref()) else {
            return None;
        };
        if self.pending.is_some()
            || self.dock_moved(dock)
            || mark.generation != self.inline_mark.generation
        {
            return None;
        }
        let n = self.inline_mark.row.checked_sub(mark.row)?;
        let skipped = n.saturating_sub(u64::from(dock.top));
        if skipped != 0 && (skipped >= block_rows as u64 || skipped == n) {
            return None;
        }
        mark.row += skipped;
        let n = n - skipped;
        if n != 0 {
            let n = n as u16;
            self.dock = Some(Dock::at(self.geometry, dock.rows + n, dock.top - n));
            self.shadow = None;
            self.inline_mark = mark;
            // Replacing visible rows is not a burst of new scrollback. Restore
            // them in the same synchronized update, leaving the usual allowance
            // for growth. Never relax the byte limit or wait on a slow writer.
            let (_, height) = geometry(self.geometry.0, self.geometry.1);
            self.rows_left = self.rows_left.saturating_add(n).min(height + super::ROWS);
        }
        Some(skipped as usize)
    }

    // Containment proves the prefix is visible, not where it starts. In
    // particular a cropping terminal clamps the column without adding rows.
    // Resolve the receipt before allowing the caller to replay the unit.
    pub(super) fn validate_rollback(&mut self, report: Option<(u16, u16)>) {
        let Some(dock) = &self.dock else { return };
        if self.rollback_proven(dock, report) {
            return;
        }
        if let Some(dock) = &mut self.dock {
            dock.position_lost = true;
        }
        if self.receipt == Some(super::PublicationStatus::Cancelled) {
            self.receipt = Some(super::PublicationStatus::Uncertain);
        }
    }

    fn rollback_proven(&self, dock: &Dock, report: Option<(u16, u16)>) -> bool {
        let width = usize::from(self.geometry.0.max(1));
        if !dock.rollback {
            // If cropping could have removed the entire dock, even the
            // last visible line may belong to the preceding transcript.
            if dock.top >= self.geometry.1 && self.may_crop(dock, report.map(|(_, y)| y)) {
                return false;
            }
            // A completed draft can also have a caret beyond the new margin.
            // A clamped column is not evidence that it moved down a line.
            return usize::from(dock.x) < width
                || report.is_none_or(|(x, y)| usize::from(x) != width - 1 || y > dock.cursor);
        }
        let old = usize::from(dock.size.0.max(1));
        let rows = usize::from(dock.cursor - dock.top);
        let at = usize::from(dock.x);
        let offset = usize::from(self.dock_offset(dock));
        if offset <= rows {
            return true;
        }
        let cropped = (at % old).min(width - 1);
        report.is_some_and(|(x, y)| {
            let (x, y) = (usize::from(x), usize::from(y));
            y >= offset && (y > usize::from(dock.top) + rows || x != cropped) && x == at % width
        })
    }

    pub fn clear_resized_dock(
        &mut self,
        cursor: impl FnOnce() -> Option<(u16, u16)>,
    ) -> io::Result<WriteStatus> {
        let (Surface::Inline(rows), Some(dock)) = (self.surface, &self.dock) else {
            return Ok(WriteStatus::Drained);
        };
        if !self.dock_moved(dock) {
            return Ok(WriteStatus::Drained);
        }
        self.require_idle()?;
        let mut buf = self.update();
        let (w, h) = self.geometry;
        let report = cursor().filter(|&(x, y)| x < w && y < h);
        self.validate_rollback(report);
        let dock = self.prepare_dock(&mut buf, rows, report.map(|(_, y)| y))?;
        // This is not a surface transition. If geometry changed during
        // the cursor probe, drain must be free to cancel before byte one:
        // the old absolute row may now contain transcript pulled from history.
        self.start(buf, None, None, Some(dock), Vec::new(), None)
    }

    pub(super) fn park_inline(
        &mut self,
        cursor: impl FnOnce() -> Option<(u16, u16)>,
    ) -> io::Result<WriteStatus> {
        let (Surface::Inline(_), Some(dock)) = (self.surface, &self.dock) else {
            return Ok(WriteStatus::Drained);
        };
        if dock.parked || dock.position_lost {
            return Ok(WriteStatus::Drained);
        }
        let (w, h) = self.geometry;
        let moved = self.dock_moved(dock);
        let anchored = !dock.lines.is_empty() || self.phase == Phase::PaintingDock;
        let offset = (!moved && anchored).then(|| self.dock_offset(dock));
        let mut next = if moved {
            let report = cursor().filter(|&(x, y)| x < w && y < h);
            self.validate_rollback(report);
            let Some(dock) = &self.dock else {
                return Ok(WriteStatus::Drained);
            };
            let Some((_, y)) = report.filter(|_| !dock.position_lost) else {
                // The primary viewport may still contain a draft. Without a reliable
                // anchor, switching is safer than guessing which visible rows to erase.
                if let Some(dock) = &mut self.dock {
                    dock.position_lost = true;
                }
                return Ok(WriteStatus::Drained);
            };
            Dock::at(
                self.geometry,
                dock.rows.min(h),
                y.saturating_sub(self.erase_offset(dock, Some(y))),
            )
        } else {
            Dock::at(self.geometry, dock.rows, dock.top)
        };
        let mut buf = self.update();
        let start = buf.len();
        if let Some(offset) = offset {
            // A multiplexer can pull history into a taller viewport before
            // reporting the new PTY size. The caret moves with the
            // dock; an absolute jump to the old top would erase the reply.
            if offset != 0 {
                write!(buf, "\x1b[{offset}A")?;
            }
            buf.push(b'\r');
        } else {
            position(&mut buf, 0, next.top)?;
        }
        let erase = buf.len();
        erase_tail(&mut buf, offset.is_none().then_some(next.top), h)?;
        let end = buf.len();
        next.parked = true;
        self.queue(buf, None, None, Some(next), Vec::new(), None);
        if let Some(p) = &mut self.pending {
            p.park = Some((start, erase, end));
        }
        self.drain()
    }

    pub fn clear_inline(&mut self) -> io::Result<WriteStatus> {
        if !matches!(self.surface, Surface::Inline(_)) || self.dock.is_none() {
            return Ok(WriteStatus::Drained);
        }
        self.require_idle()?;
        self.validate_rollback(None);
        let mut buf = self.update();
        if let Some(dock) = &self.dock
            && !dock.position_lost
        {
            self.erase_dock(&mut buf, dock, None)?;
        }
        self.start(buf, None, Some(Surface::Screen), None, Vec::new(), None)
    }

    pub(super) fn dock_moved(&self, dock: &Dock) -> bool {
        dock.position_lost || self.min_height.is_some() || dock.size != self.geometry
    }

    // Reflow can push the draft into history even with blank rows below
    // it: tmux keeps that trailing space. Borrow just enough of the blank
    // suffix as leading dock rows. Publication can reuse those blanks
    // while they're still in the viewport, not after they scroll out.
    pub(super) fn paint_rows(&self, frame: &super::Frame, rows: u16) -> u16 {
        let (Some(width), Some(dock)) = (self.reflow_width, &self.dock) else {
            return rows;
        };
        let (w, h) = frame.size();
        let rows = rows.min(h);
        // Most paints already have enough headroom even if every row
        // fills the width. Don't scan the frame twice on that path.
        let extra = usize::from(rows) * usize::from(w.div_ceil(width).saturating_sub(1));
        if extra <= usize::from(dock.top)
            || rows == h
            || self.dock_moved(dock)
            || frame.cursor().is_none()
        {
            return rows;
        }
        let cost = frame.reflow_rows(h - rows..h, width);
        let target = (cost.min(usize::from(h)) as u16).saturating_sub(dock.top);
        // A caller may keep unrelated content above its requested suffix.
        let padding = (h.saturating_sub(target)..h - rows)
            .rev()
            .take_while(|&y| frame.painted_width(y) == 0)
            .count();
        rows + padding as u16
    }

    pub(super) fn resized_inline(&self, surface: Surface) -> bool {
        matches!((surface, &self.dock), (Surface::Inline(rows), Some(dock))
            if dock.rows != rows.min(self.geometry.1.max(1)) || self.dock_moved(dock))
    }

    fn erase_dock(
        &self,
        buf: &mut Vec<u8>,
        dock: &Dock,
        y: Option<u16>,
    ) -> io::Result<Option<u16>> {
        let top = if self.dock_moved(dock) {
            let offset = self.erase_offset(dock, y);
            if offset != 0 {
                write!(buf, "\x1b[{offset}A")?;
            }
            buf.push(b'\r');
            y.map(|y| y.saturating_sub(offset))
        } else {
            position(buf, 0, dock.top)?;
            Some(dock.top)
        };
        erase_tail(buf, top, self.geometry.1)?;
        Ok(top)
    }

    pub(super) fn open_dock(&mut self, buf: &mut Vec<u8>, rows: u16) -> io::Result<Dock> {
        let h = self.geometry.1;
        let origin = self.inline_origin.take();
        if let Some((x, y)) = origin.filter(|_| h != 0) {
            let mut top = y.min(h - 1);
            if x != 0 {
                buf.extend_from_slice(b"\r\n");
                top = (top + 1).min(h - 1);
            }
            let dock = self.place_dock(buf, rows.min(h), top)?;
            position(buf, 0, dock.top)?;
            return Ok(dock);
        }
        let rows = if h == 0 { rows } else { rows.min(h) };
        for _ in 0..rows {
            buf.extend_from_slice(b"\r\n");
        }
        Ok(Dock::bottom(self.geometry, rows))
    }

    fn may_crop(&self, dock: &Dock, y: Option<u16>) -> bool {
        // Even on a reflowing terminal, a paint queued before the resize
        // can arrive afterwards with autowrap disabled. If the reported
        // caret leaves too little room for the reflowed suffix, don't count
        // speculative wraps above it when erasing the old dock.
        let (w, h) = self.geometry;
        let clipped = y.is_some_and(|y| {
            let below = usize::from(dock.cursor.saturating_sub(dock.top)) + 1;
            let room = h.saturating_sub(y + 1);
            let mut rows = 0_u16;
            dock.lines.iter().skip(below).any(|line| {
                rows = rows.saturating_add(line.width.max(1).div_ceil(w.max(1)));
                line.width != 0 && rows > room
            })
        });
        (self.reflow_width.is_none() || clipped)
            && !dock.rollback
            // A reported caret beyond the new right margin has already
            // passed rollback_proven's clamped-column check.
            && y.is_none_or(|y| {
                dock.x < self.geometry.0 && y == dock.cursor.min(self.geometry.1.saturating_sub(1))
            })
    }

    fn erase_offset(&self, dock: &Dock, y: Option<u16>) -> u16 {
        // Cropping can leave the caret unchanged even if the bottom of
        // the dock was cut off. Without evidence of a move, speculative
        // wraps above the caret could erase a committed reply.
        if self.may_crop(dock, y) {
            return dock
                .cursor
                .min(self.geometry.1.saturating_sub(1))
                .saturating_sub(dock.top);
        }
        self.dock_offset(dock).min(y.unwrap_or(u16::MAX))
    }

    fn dock_offset(&self, dock: &Dock) -> u16 {
        let (w, h) = self.geometry;
        let n = dock.cursor.saturating_sub(dock.top);
        let mut offset = n;
        if w != 0 && w < dock.size.0 {
            for row in dock.lines.iter().take(usize::from(n)) {
                offset = offset.saturating_add(row.width.saturating_sub(1) / w);
            }
            offset = offset.saturating_add(dock.x / w);
        }
        offset.min(h.saturating_sub(1))
    }

    // Only a geometry change requires reflow. Make room before inserting
    // lines so the terminal never discards the bottom of the composer.
    pub(super) fn splice_dock(
        &self,
        buf: &mut Vec<u8>,
        rows: u16,
        frame: &super::Frame,
    ) -> io::Result<Option<(Dock, Splice)>> {
        let (Some(dock), Some(old)) = (&self.dock, &self.shadow) else {
            return Ok(None);
        };
        let (w, h) = frame.size();
        let rows = rows.min(h);
        if rows == dock.rows
            || self.dock_moved(dock)
            || dock.parked
            || self.phase == Phase::PaintingDock
        {
            return Ok(None);
        }
        let next = self.place_dock(buf, rows, dock.top)?;
        let top = h - rows;
        let w = usize::from(w);
        let prefix = frame.cells[usize::from(top) * w..]
            .chunks_exact(w)
            .zip(old.cells[usize::from(h - dock.rows) * w..].chunks_exact(w))
            .take_while(|(a, b)| a == b)
            .count() as u16;
        if rows < dock.rows {
            position(buf, 0, next.top + prefix)?;
            write!(buf, "\x1b[{}M", dock.rows - rows)?;
        } else if prefix < dock.rows {
            position(buf, 0, next.top + prefix)?;
            write!(buf, "\x1b[{}L", rows - dock.rows)?;
        }
        Ok(Some((
            next,
            Splice {
                old_top: h - dock.rows,
                new_top: top,
                prefix,
            },
        )))
    }

    pub(super) fn prepare_dock(
        &self,
        buf: &mut Vec<u8>,
        rows: u16,
        cursor_y: Option<u16>,
    ) -> io::Result<Dock> {
        let dock = self
            .dock
            .as_ref()
            .ok_or_else(|| io::Error::other("inline dock is missing"))?;
        let h = self.geometry.1.max(1);
        let rows = rows.min(h);
        let moved = self.dock_moved(dock);
        if !moved && (dock.rows == rows || (dock.parked && rows < dock.rows)) {
            let mut next = dock.clone();
            next.rows = rows;
            next.parked = false;
            return Ok(next);
        }
        if dock.position_lost
            || (moved && cursor_y.is_none() && (dock.parked || !self.rollback_proven(dock, None)))
        {
            // After reflow or scrollback pullback, only the terminal knows the anchor.
            position(buf, 0, h - 1)?;
            for _ in 0..rows {
                buf.extend_from_slice(b"\r\n");
            }
            let next = Dock::bottom(self.geometry, rows);
            position(buf, 0, next.top)?;
            return Ok(next);
        }
        let top = if let Some(top) = self.erase_dock(buf, dock, cursor_y)? {
            top
        } else if dock.size.0 != self.geometry.0 || (dock.cursor >= h && self.may_crop(dock, None))
        {
            // Reflow can push the first cleared line below h - rows, especially
            // when a parked dock was only partly repainted. Without a cursor
            // report, reserve from that line before targeting the bottom by CUP.
            for _ in 1..rows {
                buf.extend_from_slice(b"\r\n");
            }
            h - rows
        } else {
            // Growth cannot undo a shrink that already moved primary rows to history.
            dock.surviving_top(self.min_height.unwrap_or(h))
        };
        let next = self.place_dock(buf, rows, top)?;
        if moved || next.top != dock.top {
            position(buf, 0, next.top)?;
        }
        Ok(next)
    }

    fn place_dock(&self, buf: &mut Vec<u8>, rows: u16, top: u16) -> io::Result<Dock> {
        let h = self.geometry.1.max(1);
        let need = rows.saturating_sub(h.saturating_sub(top));
        if need != 0 {
            position(buf, 0, h - 1)?;
            for _ in 0..need {
                buf.extend_from_slice(b"\r\n");
            }
            return Ok(Dock::bottom(self.geometry, rows));
        }
        Ok(Dock::at(self.geometry, rows, top))
    }

    pub fn publish(
        &mut self,
        unit: PublicationUnit<'_>,
        pad: u16,
    ) -> io::Result<Option<WriteStatus>> {
        let (spans, prompt) = match unit {
            PublicationUnit::Fixed(line) => return self.commit_row(line, pad),
            PublicationUnit::Prose(spans) => (spans, false),
            PublicationUnit::Prompt(lines) => (lines, true),
        };
        self.require_idle()?;
        if self.rows_left == 0 || self.row_bytes == 0 {
            return Ok(None);
        }
        let (w, h) = self.geometry;
        let eligible = if prompt {
            (1..=PublicationUnit::MAX_PROMPT_LINES).contains(&spans.len())
                && PublicationUnit::printable(spans)
        } else {
            PublicationUnit::eligible(spans)
        };
        if geometry(w, h) != self.geometry || !eligible {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "native wrapping requires printable prose and uncapped geometry",
            ));
        }
        let Surface::Inline(n) = self.surface else {
            return Err(io::Error::other(
                "inline scrollback requires an inline dock",
            ));
        };
        let n = n.clamp(1, h);
        let mut buf = self.update();
        let top = match &self.dock {
            Some(dock) if !self.dock_moved(dock) => dock.top,
            _ => self.prepare_dock(&mut buf, n, None)?.top,
        };
        // Park the entire live tail before autowrap can scroll it into history.
        // Include the inset so the native row count matches terminal wrapping.
        buf.extend_from_slice(b"\x1b[?25l\x1b[0m");
        position(&mut buf, 0, top)?;
        let anchor = buf.len();
        erase_tail(&mut buf, Some(top), h)?;
        buf.extend_from_slice(b"\x1b[?7h");
        let payload = buf.len();
        let inset = usize::from(pad.min(w - 1));
        let mut cells = inset;
        let mut rows = 0;
        buf.resize(payload + inset, b' ');
        let mut style = self.reset_style();
        for (i, span) in spans.iter().enumerate() {
            if prompt && i > 0 {
                rows += cells.div_ceil(usize::from(w));
                // Advance before returning to column zero. A resize between
                // CR and LF can reflow the completed line under the cursor,
                // so the next marker overwrites its continuation.
                buf.extend_from_slice(b"\n\r");
                buf.resize(buf.len() + inset, b' ');
                cells = inset;
            }
            if style != Some(span.style) {
                attributes(&mut buf, span.style, self.palette.as_ref())?;
                style = Some(span.style);
            }
            if prompt {
                // Only the marker is non-ASCII. Never admit control bytes
                // or unknown-width glyphs from the prompt itself.
                buf.extend_from_slice(PublicationUnit::PROMPT_MARKER.as_bytes());
                cells += 2;
            }
            buf.extend_from_slice(span.text.as_bytes());
            cells += span.text.len();
        }
        if style != self.reset_style() {
            buf.extend_from_slice(b"\x1b[0m");
        }
        rows += cells.div_ceil(usize::from(w));
        let tx = Transaction {
            anchor,
            payload,
            delimiter: buf.len(),
            layout: Layout::Prose { rows },
            interrupted: None,
        };
        // LF cancels pending wrap and enters the first dock row. Reserving
        // n-1 more scrolls only max(0, top+rows+n-h).
        buf.extend_from_slice(b"\n\r");
        buf.extend(std::iter::repeat_n(b'\n', usize::from(n - 1)));
        let dock = Dock::at(self.geometry, n, top);
        self.start(buf, None, None, Some(dock), Vec::new(), Some(tx))
            .map(Some)
    }

    fn commit_row(&mut self, line: &[Span], pad: u16) -> io::Result<Option<WriteStatus>> {
        self.require_idle()?;
        if self.rows_left == 0 {
            return Ok(None);
        }
        let Surface::Inline(n) = self.surface else {
            return Err(io::Error::other(
                "inline scrollback requires an inline dock",
            ));
        };
        let (w, h) = self.geometry;
        let w = geometry(w, h).0;
        let mut buf = self.update();
        let resized = self.resized_inline(self.surface);
        // When a live preview becomes history, consume its rows from the top.
        // The bottom-aligned suffix stays where it was, including the draft.
        let consume = self
            .dock
            .as_ref()
            .filter(|d| n < d.rows && !self.dock_moved(d) && !d.lines.is_empty());
        let mut dock = if let Some(old) = consume {
            let mut next = old.clone();
            next.rows -= 1;
            next.lines.remove(0);
            next
        } else {
            self.prepare_dock(&mut buf, n, None)?
        };
        let top = dock.top;
        buf.extend_from_slice(b"\x1b[?25l\x1b[?7l\x1b[0m");
        let mut anchor = None;
        // A transition may have reserved a fresh dock without erasing it.
        // Only a preceding publication guarantees that empty lines are clear.
        if consume.is_some()
            || !dock.lines.is_empty()
            || (self.phase != Phase::PaintingDock && !resized)
        {
            position(&mut buf, 0, top)?;
            anchor = Some(buf.len());
            if consume.is_some() {
                buf.extend_from_slice(b"\x1b[K");
            } else if !dock.lines.is_empty() {
                // IL opens a row for the result. At the physical bottom it
                // drops only the final row, which the next paint must restore.
                buf.extend_from_slice(b"\x1b[1L");
                if top + dock.rows == h {
                    dock.lines
                        .truncate(usize::from(dock.rows.saturating_sub(1)));
                }
            } else {
                erase_tail(&mut buf, Some(top), h)?;
            }
        }
        let pad = pad.min(w);
        let mut at = Some(pad);
        let mut width = 0;
        let reset = self.reset_style();
        let mut style = reset;
        position(&mut buf, pad, top)?;
        let anchor = anchor.unwrap_or(buf.len());
        let mut text = usize::MAX;
        glyphs(line, padded_width(w, pad), |x, g, n, next| {
            let x = x + pad;
            if at != Some(x) {
                position(&mut buf, x, top)?;
            }
            if style != Some(next) {
                style = Some(next);
                attributes(&mut buf, next, self.palette.as_ref())?;
            }
            text = text.min(buf.len());
            buf.extend_from_slice(g.as_bytes());
            width = x + n as u16;
            at = g.is_ascii().then_some(width);
            Ok::<_, io::Error>(())
        })?;
        if style != reset {
            buf.extend_from_slice(b"\x1b[0m");
        }
        dock.x = 0;
        let slack = top < h.saturating_sub(dock.rows);
        if slack {
            dock.cursor = top;
            buf.push(b'\r');
            // A relative advance stays below the row even if slack disappears during resize.
        } else {
            dock.cursor = h - 1;
            position(&mut buf, 0, dock.cursor)?;
            // Only LF at the physical bottom publishes one row above the inline dock.
        }
        let row = Transaction {
            anchor,
            payload: text.min(buf.len()),
            delimiter: buf.len(),
            layout: Layout::Fixed { width, slack },
            interrupted: None,
        };
        buf.extend_from_slice(if slack { b"\x1bD" } else { b"\n" });
        buf.extend_from_slice(b"\x1b[?7h");
        if self.row_bytes != ROW_BYTES && buf.len() > self.row_bytes {
            buf.clear();
            self.scratch = buf;
            return Ok(None);
        }
        self.start(buf, None, None, Some(dock), Vec::new(), Some(row))
            .map(Some)
    }
}

#[cfg(test)]
mod scrollback;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Color, Frame};

    #[test]
    fn resize_and_history_present_only_after_publication_and_paint() {
        let mut out = ShadowDiff::new(Vec::new());
        for (w, text) in [
            (24, "draft"),
            (18, "resized"),
            (18, "history"),
            (18, "back"),
        ] {
            out.set_geometry((w, 8));
            if text == "history" {
                out.enter_alt(|| None).unwrap();
            } else {
                out.enter_inline(3).unwrap();
                out.clear_resized_dock(|| None).unwrap();
                out.commit_row(&[Span::new("result", Style::default())], 0)
                    .unwrap()
                    .unwrap();
            }
            assert!(out.shadow().is_none());
            let mut frame = Frame::new(w, 8);
            frame.put_str(0, 5, text, Style::default());
            out.paint(frame).unwrap();
            let bytes = std::mem::take(&mut out.out);
            let body = bytes
                .strip_prefix(super::super::BEGIN)
                .unwrap()
                .strip_suffix(super::super::END)
                .unwrap();
            let body = std::str::from_utf8(body).unwrap();
            assert!(!body.contains("\x1b[?2026"), "{body:?}");
            assert!(body.contains(text), "{body:?}");
            if text != "history" {
                assert!(body.contains("result"));
            }
        }
    }

    #[test]
    fn changing_dock_height_paints_inside_one_synchronized_update() {
        use super::super::{BEGIN, END};

        let mut out = ShadowDiff::new(Vec::new());
        out.set_geometry((12, 8));
        out.enter_inline(6).unwrap();
        let mut frame = Frame::new(12, 8);
        frame.put_str(0, 2, "old popup", Style::default());
        out.paint(frame).unwrap();
        out.out.clear();

        out.enter_inline(5).unwrap();
        let mut frame = Frame::new(12, 8);
        frame.put_str(0, 3, "new popup", Style::default());
        frame.set_cursor(Some((2, 4)));
        out.paint(frame).unwrap();
        let bytes = out.into_inner();
        let body = bytes
            .strip_prefix(BEGIN)
            .unwrap()
            .strip_suffix(END)
            .unwrap();
        let body = std::str::from_utf8(body).unwrap();
        assert!(!body.split('\x1b').any(|s| {
            s.starts_with('[')
                && s.find(|c: char| c.is_ascii_alphabetic())
                    .is_some_and(|i| s.as_bytes()[i] == b'T')
        }));
        assert!(body.starts_with("\x1b[3;1H\x1b[1M"));
        assert!(body.contains("\x1b[3;1Hnew popup"), "{body:?}");
        assert!(body.ends_with("\x1b[4;3H\x1b[?25h\x1b[?7h"));
        assert!(!body.contains("\x1b[?2026"));
    }

    #[test]
    fn leading_plain_text_gets_contrast_and_resets_on_both_surfaces() {
        if crossterm::style::Colored::ansi_color_disabled_memoized()
            || std::env::var_os("CLICOLOR").is_some_and(|v| v == "0")
        {
            return;
        }
        let mut decoder = crate::Decoder::default();
        decoder.expect_colors();
        decoder.feed(b"\x1b]10;rgb:68/68/68\x07\x1b]11;rgb:60/60/60\x07");
        for inline in [false, true] {
            let mut out = ShadowDiff::new(Vec::new()).with_palette(decoder.palette());
            if inline {
                out.set_geometry((48, 17));
                out.enter_inline(2).unwrap();
                out.commit_row(&[Span::new("plain", Style::default())], 0)
                    .unwrap();
            } else {
                let mut frame = Frame::new(48, 17);
                frame.put_str(0, 0, "plain", Style::default());
                out.paint(frame).unwrap();
            }
            let ansi = String::from_utf8(out.into_inner()).unwrap();
            let (_, rest) = ansi.split_once("\x1b[38;2;255;255;255mplain").unwrap();
            assert!(rest.contains("\x1b[0m"), "{ansi:?}");
        }
    }

    #[test]
    fn styled_rows_keep_graphemes_and_attributes_on_both_surfaces() {
        let style = Style {
            fg: Some(Color::DarkCyan),
            bg: Some(Color::DarkYellow),
            bold: true,
            dim: true,
            italic: true,
            ..Style::default()
        };
        let spans = [
            Span::new("e", style),
            Span::new("\u{301} x\x1b", Style::default()),
        ];
        let mut frame = Frame::new(10, 4);
        frame.put_spans(1, 0, &spans, 5);
        assert_eq!(frame.cells()[1].style, style);
        assert_eq!(frame.cells()[2].ch, ' ');
        assert_eq!(frame.cells()[3].ch, 'x');
        assert_eq!(frame.cells()[4].ch, '�');

        let sgr = if crossterm::style::Colored::ansi_color_disabled_memoized() {
            "\x1b[1m\x1b[2m\x1b[3me\u{301}"
        } else {
            "\x1b[38;5;6m\x1b[48;5;3m\x1b[1m\x1b[2m\x1b[3me\u{301}"
        };
        let mut screen = ShadowDiff::new(Vec::new());
        assert!(screen.paint(frame).is_ok());
        let ansi = String::from_utf8_lossy(&screen.into_inner()).into_owned();
        assert!(ansi.contains(sgr), "{ansi:?}");
        assert!(ansi.contains("\x1b[0m x�"));

        let mut inline = ShadowDiff::new(Vec::new());
        inline.set_geometry((10, 4));
        assert!(inline.enter_inline(2).is_ok());
        assert!(inline.commit_row(&spans, 0).is_ok());
        assert!(matches!(
            inline.take_publication(),
            Some(super::super::PublicationStatus::Published)
        ));
        let ansi = String::from_utf8_lossy(&inline.into_inner()).into_owned();
        assert!(ansi.contains(sgr), "{ansi:?}");
        assert!(ansi.contains("\x1b[0m x�"));
        assert!(!ansi.contains("\x1b]"));
    }
}
