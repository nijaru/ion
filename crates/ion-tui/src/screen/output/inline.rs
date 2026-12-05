use std::io::{self, Write};

use super::{
    super::{Span, Style, geometry, glyphs},
    Dock, ROW_BYTES, RowWrite, ShadowDiff, Surface, WriteStatus, attributes, position,
};

impl<W: Write> ShadowDiff<W> {
    pub(crate) fn clear_resized_dock(&mut self) -> io::Result<WriteStatus> {
        let (Surface::Inline(rows), Some(dock)) = (self.surface, self.dock) else {
            return Ok(WriteStatus::Drained);
        };
        if dock.size == self.geometry {
            return Ok(WriteStatus::Drained);
        }
        self.require_idle()?;
        let mut buf = self.update();
        let dock = self.prepare_dock(&mut buf, rows)?;
        self.start(buf, None, Some(self.surface), Some(dock), Vec::new(), None)
    }

    pub(crate) fn clear_inline(&mut self) -> io::Result<WriteStatus> {
        let (Surface::Inline(_), Some(dock)) = (self.surface, self.dock) else {
            return Ok(WriteStatus::Drained);
        };
        self.require_idle()?;
        let mut buf = self.update();
        self.erase_dock(&mut buf, dock)?;
        self.start(buf, None, Some(Surface::Screen), None, Vec::new(), None)
    }

    pub(super) fn resized_inline(&self) -> bool {
        matches!((self.surface, self.dock), (Surface::Inline(rows), Some(dock))
            if dock.rows != rows || dock.size != self.geometry)
    }

    fn erase_dock(&self, buf: &mut Vec<u8>, dock: Dock) -> io::Result<()> {
        let (_, h) = self.geometry;
        let offset = dock.cursor.saturating_sub(dock.top);
        if h == dock.size.1 {
            position(buf, 0, dock.top)?;
        } else {
            // The emulator can move the cursor with the dock as rows enter or leave scrollback.
            if offset != 0 {
                write!(buf, "\x1b[{offset}A")?;
            }
            buf.push(b'\r');
        }
        buf.extend_from_slice(b"\x1b[J");
        Ok(())
    }

    pub(super) fn prepare_dock(&self, buf: &mut Vec<u8>, rows: u16) -> io::Result<Dock> {
        let dock = self
            .dock
            .ok_or_else(|| io::Error::other("inline dock is missing"))?;
        if dock.size == self.geometry && dock.rows == rows {
            return Ok(dock);
        }
        self.erase_dock(buf, dock)?;
        let h = self.geometry.1;
        let mut next = Dock::bottom(self.geometry, rows);
        let need = if h == dock.size.1 {
            next.top = next.top.min(dock.top);
            dock.top - next.top
        } else if h < dock.size.1 {
            // A resize may have clipped every row below the cursor.
            rows.saturating_sub((dock.cursor.saturating_sub(dock.top) + 1).min(h))
        } else {
            rows.saturating_sub(dock.rows)
        };
        if need != 0 {
            position(buf, 0, h - 1)?;
            for _ in 0..need {
                buf.extend_from_slice(b"\r\n");
            }
        }
        next.cursor = next.top;
        if h != dock.size.1 || need != 0 {
            position(buf, 0, next.top)?;
        }
        Ok(next)
    }

    pub(crate) fn commit_row(&mut self, line: &[Span]) -> io::Result<Option<WriteStatus>> {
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
        let resized = self.resized_inline();
        let mut dock = self.prepare_dock(&mut buf, n)?;
        let top = dock.top;
        buf.extend_from_slice(b"\x1b[?25l\x1b[?7l\x1b[0m");
        if !self.publishing && !resized {
            position(&mut buf, 0, top)?;
            buf.extend_from_slice(b"\x1b[J");
        }
        let mut at = Some(0);
        let mut style = Style::default();
        position(&mut buf, 0, top)?;
        glyphs(line, w, |x, g, n, next| {
            if at != Some(x) {
                position(&mut buf, x, top)?;
            }
            if style != next {
                style = next;
                attributes(&mut buf, style)?;
            }
            buf.extend_from_slice(g.as_bytes());
            at = g.is_ascii().then_some(x + n as u16);
            Ok::<_, io::Error>(())
        })?;
        if style != Style::default() {
            buf.extend_from_slice(b"\x1b[0m");
        }
        let row = if top < h.saturating_sub(n) {
            dock.top += 1;
            dock.cursor = dock.top;
            position(&mut buf, 0, dock.cursor)?;
            RowWrite::Slack
        } else {
            dock.cursor = h - 1;
            position(&mut buf, 0, dock.cursor)?;
            // Only LF at the physical bottom publishes one row above the inline dock.
            let lf = buf.len();
            buf.push(b'\n');
            RowWrite::Scroll { lf }
        };
        buf.extend_from_slice(b"\x1b[?7h");
        if self.row_bytes != ROW_BYTES && buf.len() > self.row_bytes {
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
        assert!(body.starts_with("\x1b[3;1H\x1b[J"));
        assert!(body.contains("\x1b[3;1Hnew popup"));
        assert!(body.ends_with("\x1b[4;3H\x1b[?25h\x1b[?7h"));
        assert!(!body.contains("\x1b[?2026"));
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
        assert!(inline.commit_row(&spans).is_ok());
        assert!(matches!(
            inline.take_row(),
            Some(super::super::RowStatus::Published)
        ));
        let ansi = String::from_utf8_lossy(&inline.into_inner()).into_owned();
        assert!(ansi.contains(sgr), "{ansi:?}");
        assert!(ansi.contains("\x1b[0m x�"));
        assert!(!ansi.contains("\x1b]"));
    }
}
