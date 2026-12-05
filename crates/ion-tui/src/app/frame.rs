use super::{Frame, Mode, Paint, Style, TuiApp};

impl TuiApp {
    pub(super) fn frame(&mut self, paint: Paint) -> Frame {
        let (w, h) = self.size;
        let mut frame = Frame::new(w, h);
        let detail = self.mode != Mode::Inline;
        if paint == Paint::Stream || self.live_geometry != Some((w, detail)) {
            let live = self.transcript.live();
            self.live_rows.update(live, w, detail, self.live_append);
            self.live_append = true;
            self.live_geometry = Some((w, detail));
        }
        let (top, bottom) = match self.mode {
            Mode::Viewer => (0, h),
            Mode::Inline => (h - self.dock, self.paint_composer(&mut frame, self.dock)),
            Mode::Fullscreen => (0, self.paint_composer(&mut frame, h)),
        };
        let n = usize::from(bottom.saturating_sub(top));
        let live = self.live_rows.slices();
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

    fn paint_composer(&mut self, frame: &mut Frame, available: u16) -> u16 {
        let (w, h) = frame.size();
        let margin = if w > 2 { 2 } else { 0 };
        let rows = self.composer.layout();
        let n = rows.ranges.len().min(usize::from(available.div_ceil(2)));
        let start = rows.row.saturating_sub(n - 1).min(rows.ranges.len() - n);
        let y = h - n as u16;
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
        if y > h - available {
            let status = if self.stopping {
                "Stopping"
            } else if self.compacting {
                "Compacting..."
            } else if let Some(status) = &self.status {
                status
            } else if self.passive {
                "Interrupted turn paused; type /resume to recover"
            } else if self.active.is_some() {
                "Working"
            } else {
                ""
            };
            let n = self.follow_ups.len();
            let queued;
            let status = if n == 0 {
                status
            } else if self.stopping {
                queued = format!("{status} · {n} queued");
                &queued
            } else if self.active.is_some() || self.compacting {
                queued = format!("{status} · {n} queued (Esc to stop)");
                &queued
            } else {
                queued = format!("{n} queued · {status}");
                &queued
            };
            frame.put_str(
                0,
                y - 1,
                status,
                Style {
                    dim: true,
                    ..Style::default()
                },
            );
            return y - 1;
        }
        y
    }
}
