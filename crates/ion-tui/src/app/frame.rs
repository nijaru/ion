use std::ops::Range;

use super::{Frame, Mode, Paint, Style, TuiApp};
use crate::{
    Picker,
    display::spans,
    view::{
        Row,
        style::{BRAND, DIM, WARN},
    },
};

pub(super) struct ComposerLayout {
    input: Range<u16>,
    framed: bool,
    pub(super) popup: Range<u16>,
    top: u16,
}

impl ComposerLayout {
    pub(super) fn status_room(&self) -> u16 {
        self.popup.start - self.top
    }
}

impl TuiApp {
    pub(super) fn update_live(&mut self, paint: Paint) {
        let w = self.size.0;
        let thinking = self.thinking;
        if paint == Paint::Stream || self.live_dirty || self.live_geometry != Some((w, thinking)) {
            let live = self.transcript.live();
            self.live_rows.update(live, w, thinking, self.live_append);
            self.live_append = true;
            self.live_geometry = Some((w, thinking));
            self.live_dirty = false;
            self.invalidate_search();
        }
    }

    pub(super) fn composer_layout(&mut self) -> ComposerLayout {
        let h = self.size.1;
        let framed = h >= 4;
        let rule = u16::from(framed);
        let end = h - u16::from(h > 1) - rule;
        let max = h.div_ceil(2).min(end - rule);
        let n = self.composer.visible_rows(usize::from(max)) as u16;
        let input = end - n..end;
        let before = input.start - rule;
        // A full inline dock scrolls each committed row off-screen immediately.
        let top = u16::from(self.mode == Mode::Inline && before > 0);
        let n = if self.size.0 > 2 {
            (self.complete.len() as u16).min(before - top)
        } else {
            0
        };
        ComposerLayout {
            input,
            framed,
            popup: before - n..before,
            top,
        }
    }

    pub(super) fn dock_rows(&self, layout: &ComposerLayout) -> u16 {
        let h = self.size.1;
        if let Some(menu) = &self.menu {
            return (2 + menu.picker.len().min(Picker::<()>::MAX_VISIBLE) as u16).min(h);
        }
        let status = self.status_rows(layout.status_room()).len() as u16;
        let live = self
            .live_rows
            .slices()
            .iter()
            .map(|rows| rows.len())
            .sum::<usize>();
        h - layout.popup.start + (status + live.min(6) as u16).min(layout.status_room())
    }

    pub(super) fn frame(&mut self, layout: &ComposerLayout) -> Frame {
        let (w, h) = self.size;
        let mut frame = Frame::new(w, h);
        let top = if self.mode == Mode::Inline {
            h - self.dock
        } else {
            0
        };
        if self.mode != Mode::Viewer && h > 1 {
            frame.put_str(
                0,
                h - 1,
                &self.footer.paint_line(w, self.usage, self.thinking),
                DIM,
            );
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
            self.update_search();
            let text = self.viewer_header();
            let rows = self.viewer_header_rows();
            let header = rows - u16::from(self.search.is_some());
            for (y, r) in (0..header).zip(spans(text, w)) {
                frame.put_str(
                    0,
                    y,
                    &text[r],
                    if self.workspace_notice.is_some() {
                        WARN
                    } else {
                        DIM
                    },
                );
            }
            if let Some(search) = &self.search {
                frame.put_str(0, header, &search.header(w), BRAND);
            }
            (rows, h)
        } else {
            (top, self.paint_composer(&mut frame, layout))
        };
        let n = usize::from(bottom.saturating_sub(top));
        let live = self.live_rows.slices();
        let detail = self.mode != Mode::Inline;
        let rows = if detail {
            self.viewport.set_geometry(w, true, self.thinking);
            let hit = self.search.as_ref().and_then(super::history::Search::hit);
            self.viewport.render(self.transcript.items(), live, n, hit)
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
        if self.mode == Mode::Fullscreen
            && n != 0
            && self.transcript.items().is_empty()
            && rows.is_empty()
        {
            frame.put_spans(0, top, &self.footer.header().spans, w);
        }
        for (i, row) in rows.iter().enumerate() {
            frame.put_spans(0, top + i as u16, &row.spans, w);
        }
        frame
    }

    fn viewer_header(&self) -> &str {
        self.workspace_notice.as_deref().unwrap_or(
            "History · / search · Ctrl+O / Esc close · ↑↓/PgUp/PgDn scroll · End follows",
        )
    }

    pub(super) fn viewer_header_rows(&self) -> u16 {
        let search = u16::from(self.search.is_some());
        let available = self.size.1.saturating_sub(search);
        let header = if self.workspace_notice.is_some() {
            spans(self.viewer_header(), self.size.0)
                .take(usize::from(available.min(6)))
                .count() as u16
        } else {
            u16::from(search == 0)
        };
        header + search
    }

    fn paint_composer(&mut self, frame: &mut Frame, layout: &ComposerLayout) -> u16 {
        let w = frame.size().0;
        let margin = if w > 2 { 2 } else { 0 };
        let n = layout.input.len();
        let rows = self.composer.layout();
        let start = rows.row.saturating_sub(n - 1).min(rows.ranges.len() - n);
        let y = layout.input.start;
        if margin != 0 {
            frame.put_str(0, y, "›", BRAND);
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
        if layout.framed {
            let rule = "─".repeat(usize::from(w));
            frame.put_str(0, layout.popup.end, &rule, DIM);
            frame.put_str(0, layout.input.end, &rule, DIM);
        }
        self.complete.paint(frame, layout.popup.clone());
        let status = self.status_rows(layout.status_room());
        let y = layout.popup.start - status.len() as u16;
        for (i, row) in status.iter().enumerate() {
            frame.put_spans(0, y + i as u16, &row.spans, w);
        }
        y
    }

    pub(super) fn status_rows(&self, available: u16) -> Vec<Row> {
        let mut rows = Vec::new();
        let w = self.size.0;
        for (s, style) in [
            (self.workspace_notice.as_deref(), WARN),
            (self.status.as_deref(), DIM),
        ] {
            if let Some(s) = s {
                rows.extend(spans(s, w).take(6).map(|r| Row::plain(&s[r], style)));
            }
        }
        if self.complete.is_loading() {
            rows.push(Row::plain("Scanning workspace files…", DIM));
        }
        let live = self.transcript.live();
        let queued = self.follow_ups.len() + self.pending_steers.len();
        let thinking = !self.thinking && !live.reasoning.is_empty() && live.text.is_empty();
        let activity = if self.stopping() {
            self.activity.row("Stopping", "", false, queued, w)
        } else if self.compacting {
            self.activity
                .row("Compacting context", " · Esc to cancel", false, queued, w)
        } else if self.passive {
            let mut row = Row::plain("Interrupted turn paused; type /resume to recover", DIM);
            if queued != 0 {
                row.push(&format!(" · {queued} queued"), DIM);
            }
            row
        } else if self.active.is_some() {
            let tool = live.active_tools.first().map(|s| s.replacen(": ", " ", 1));
            let label = tool
                .as_deref()
                .unwrap_or(if thinking { "Thinking" } else { "Working" });
            let thinking = thinking && tool.is_none();
            self.activity.row(
                label,
                if thinking { "" } else { " · Esc to stop" },
                thinking,
                queued,
                w,
            )
        } else if queued != 0 {
            Row::plain(format!("{queued} queued"), DIM)
        } else {
            Row::default()
        };
        if !activity.spans.is_empty() {
            rows.push(activity);
        }
        if rows.len() > usize::from(available.min(6)) {
            rows.drain(..rows.len() - usize::from(available.min(6)));
        }
        rows
    }
}
