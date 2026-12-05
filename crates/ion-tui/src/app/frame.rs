use super::{Frame, Mode, Paint, Style, TuiApp};
use crate::{Picker, display::spans};

const DIM: Style = Style {
    fg: None,
    bold: false,
    dim: true,
    italic: false,
    reverse: false,
};

impl TuiApp {
    pub(super) fn update_live(&mut self, paint: Paint) {
        let w = self.size.0;
        let detail = self.mode != Mode::Inline;
        if paint == Paint::Stream || self.live_dirty || self.live_geometry != Some((w, detail)) {
            let live = self.transcript.live();
            self.live_rows.update(live, w, detail, self.live_append);
            self.live_append = true;
            self.live_geometry = Some((w, detail));
            self.live_dirty = false;
        }
    }

    pub(super) fn input_rows(&mut self) -> u16 {
        let h = self.size.1;
        self.composer.visible_rows(usize::from(h.div_ceil(2))) as u16
    }

    pub(super) fn dock_rows(&mut self) -> u16 {
        let h = self.size.1;
        if let Some(menu) = &self.menu {
            return (2 + menu.picker.len().min(Picker::<()>::MAX_VISIBLE) as u16).min(h);
        }
        let input = self.input_rows();
        let status = self.status_rows(h.saturating_sub(input + 1)).len() as u16;
        let live = self
            .live_rows
            .slices()
            .iter()
            .map(|rows| rows.len())
            .sum::<usize>();
        (input + status + 1 + live.min(6) as u16).min(h)
    }

    pub(super) fn frame(&mut self) -> Frame {
        let (w, h) = self.size;
        let mut frame = Frame::new(w, h);
        let top = if self.mode == Mode::Inline {
            h - self.dock
        } else {
            0
        };
        if self.mode != Mode::Viewer {
            frame.put_str(0, h - 1, &self.footer.line(w, self.usage), DIM);
        }
        if let Some(menu) = &mut self.menu {
            frame.put_str(
                0,
                top,
                &format!("{} · ↑↓ select · Enter confirm · Esc close", menu.title),
                DIM,
            );
            menu.picker.paint_until(&mut frame, 0, top + 1, h - 1);
            return frame;
        }
        let (top, bottom) = if self.mode == Mode::Viewer {
            let text = self.viewer_header();
            let rows = self.viewer_header_rows();
            for (y, r) in (0..rows).zip(spans(text, w)) {
                frame.put_str(0, y, &text[r], DIM);
            }
            (rows, h)
        } else {
            (top, self.paint_composer(&mut frame, top))
        };
        let n = usize::from(bottom.saturating_sub(top));
        let live = self.live_rows.slices();
        let detail = self.mode != Mode::Inline;
        let rows = if detail {
            self.viewport
                .render(self.transcript.items(), live, w, n, true)
        } else {
            live.into_iter()
                .flatten()
                .skip(
                    live.iter()
                        .map(|rows| rows.len())
                        .sum::<usize>()
                        .saturating_sub(n),
                )
                .cloned()
                .collect()
        };
        let top = if detail {
            top
        } else {
            bottom - rows.len() as u16
        };
        for (i, row) in rows.iter().enumerate() {
            frame.put_str(0, top + i as u16, row, Style::default());
        }
        frame
    }

    fn viewer_header(&self) -> &str {
        self.workspace_notice
            .as_deref()
            .unwrap_or("History · Ctrl+O / Esc close · ↑↓/PgUp/PgDn scroll · End follows")
    }

    pub(super) fn viewer_header_rows(&self) -> u16 {
        if self.workspace_notice.is_some() {
            spans(self.viewer_header(), self.size.0)
                .take(usize::from(self.size.1.min(6)))
                .count() as u16
        } else {
            1
        }
    }

    fn paint_composer(&mut self, frame: &mut Frame, top: u16) -> u16 {
        let (w, h) = frame.size();
        let end = h.saturating_sub(u16::from(h > 1));
        let margin = if w > 2 { 2 } else { 0 };
        let n = usize::from(self.input_rows().min(end.saturating_sub(top)));
        if n == 0 {
            return end;
        }
        let rows = self.composer.layout();
        let start = rows.row.saturating_sub(n - 1).min(rows.ranges.len() - n);
        let y = end - n as u16;
        if margin != 0 {
            frame.put_str(
                0,
                y,
                "›",
                Style {
                    bold: true,
                    ..Style::default()
                },
            );
        }
        for (i, row) in rows.ranges[start..start + n].iter().enumerate() {
            frame.put_str_width(
                margin,
                y + i as u16,
                &rows.text[row.clone()],
                Style::default(),
                w - margin,
            );
        }
        let x = (usize::from(margin) + rows.col).min(usize::from(w - 1));
        frame.set_cursor(Some((x as u16, y + (rows.row - start) as u16)));
        let status = self.status_rows(y - top);
        let y = y - status.len() as u16;
        for (i, row) in status.iter().enumerate() {
            frame.put_str(0, y + i as u16, row, DIM);
        }
        y
    }

    pub(super) fn status_rows(&self, available: u16) -> Vec<String> {
        if available == 0 {
            return Vec::new();
        }
        let status = if let Some(status) = &self.status {
            status.as_str()
        } else if self.stopping {
            "Stopping"
        } else if self.compacting {
            "Compacting..."
        } else if self.passive {
            "Interrupted turn paused; type /resume to recover"
        } else if self.active.is_some() && self.transcript.live().active_tools.is_empty() {
            "Working"
        } else {
            ""
        };
        let status = match (&self.workspace_notice, status) {
            (Some(notice), "") => notice.clone(),
            (Some(notice), status) => format!("{notice} · {status}"),
            (None, status) => status.to_owned(),
        };
        let n = self.follow_ups.len();
        let status = match (status.as_str(), n) {
            ("", 0) => return Vec::new(),
            (s, 0) => s.to_owned(),
            ("", n) => format!("{n} queued"),
            (s, n) => format!("{s} · {n} queued"),
        };
        spans(&status, self.size.0)
            .take(usize::from(available.min(6)))
            .map(|r| status[r].into())
            .collect()
    }
}
