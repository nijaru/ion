use std::io::{self, Write};

use unicode_segmentation::UnicodeSegmentation;

use super::{super::geometry, Dock, ROW_BYTES, ShadowDiff, Surface, WriteStatus, glyph, position};

impl<W: Write> ShadowDiff<W> {
    pub(crate) fn clear_resized_dock(&mut self) -> io::Result<WriteStatus> {
        let (Surface::Inline(rows), Some(dock)) = (self.surface, self.dock) else {
            return Ok(WriteStatus::Drained);
        };
        if (dock.size, dock.rows) == (self.geometry, rows) {
            return Ok(WriteStatus::Drained);
        }
        self.clear_dock(dock, Surface::Inline(rows))
    }

    pub(crate) fn clear_inline(&mut self) -> io::Result<WriteStatus> {
        let (Surface::Inline(_), Some(dock)) = (self.surface, self.dock) else {
            return Ok(WriteStatus::Drained);
        };
        self.clear_dock(dock, Surface::Screen)
    }

    fn clear_dock(&mut self, dock: Dock, surface: Surface) -> io::Result<WriteStatus> {
        self.require_idle()?;
        let (_, h) = self.geometry;
        let mut buf = self.update();
        let offset = dock.cursor.saturating_sub(dock.top());
        if h == dock.size.1 {
            position(&mut buf, 0, dock.top())?;
        } else {
            // The emulator can move the cursor with the dock as rows enter or leave scrollback.
            if offset != 0 {
                write!(buf, "\x1b[{offset}A")?;
            }
            buf.push(b'\r');
        }
        buf.extend_from_slice(b"\x1b[J");
        if let Surface::Inline(rows) = surface {
            let old_rows = if h < dock.size.1 {
                // A resize may have clipped every row below the cursor.
                (offset + 1).min(h)
            } else {
                dock.rows
            };
            if rows > old_rows {
                position(&mut buf, 0, h - 1)?;
                for _ in old_rows..rows {
                    buf.extend_from_slice(b"\r\n");
                }
            } else if dock.size == self.geometry && rows < old_rows {
                // Closing the gap keeps the most recent committed row adjacent to the dock.
                write!(buf, "\x1b[{}T", old_rows - rows)?;
            }
        }
        self.dock = None;
        self.start(buf, None, Some(surface), Vec::new(), None)
    }

    pub(crate) fn commit_row(&mut self, line: &str) -> io::Result<Option<WriteStatus>> {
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
        let top = h.saturating_sub(n);
        let mut buf = self.update();
        buf.extend_from_slice(b"\x1b[?25l\x1b[?7l\x1b[0m");
        if !self.publishing {
            position(&mut buf, 0, top)?;
            buf.extend_from_slice(b"\x1b[J");
        }
        let mut at = Some(0);
        position(&mut buf, 0, top)?;
        for (x, (g, n)) in line.graphemes(true).scan(0, |x, g| {
            let (g, n) = glyph(g, w, *x);
            let at = *x;
            *x += n;
            (*x <= usize::from(w)).then_some((at, (g, n)))
        }) {
            if n == 0 {
                continue;
            }
            if at != Some(x) {
                position(&mut buf, x as u16, top)?;
            }
            buf.extend_from_slice(g.as_bytes());
            at = g.is_ascii().then_some(x + n);
        }
        position(&mut buf, 0, h - 1)?;
        // Only LF at the physical bottom publishes one row above the inline dock.
        let lf = buf.len();
        buf.extend_from_slice(b"\n\x1b[?7h");
        if self.row_bytes != ROW_BYTES && buf.len() > self.row_bytes {
            return Ok(None);
        }
        self.start(buf, None, None, Vec::new(), Some(lf)).map(Some)
    }
}
