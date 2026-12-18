use super::{Frame, Paint, Surface, TuiApp, dock::DockLayout, footer};
use crate::{
    display::{content_width, margin, spans},
    view::{
        ItemGroup, last_group,
        style::{BRAND, DIM, WARN},
    },
};

impl TuiApp {
    pub(super) fn update_live(&mut self, paint: Paint) {
        let w = content_width(self.size.0);
        let thinking = self.thinking;
        let grouped = self.tool_display.grouped && !self.expanded();
        let inline = self.inline();
        // Both live notices and committed results can replace tool rows.
        // A tracked search hit is repositioned by update_search instead.
        if self.live_dirty
            && !self.viewport.is_at_hit()
            && let Some(crate::view::Anchor::LiveTail { row }) = self.viewport.anchor()
            && self.live_rows.is_tool_row(row)
        {
            self.viewport.follow();
        }
        let changed = self
            .viewport
            .reflow_live(&mut self.live_rows, |rows, open| {
                let mut changed = false;
                if paint == Paint::Stream || self.live_dirty || !rows.fits(w, thinking) {
                    let batch = open
                        .filter(|_| grouped)
                        .map(|b| (b, b.start == self.transcript.items().len()));
                    changed = rows.update_batch(
                        self.transcript.live(),
                        w,
                        thinking,
                        self.live_append,
                        batch,
                        self.transcript.items().last().and_then(|item| {
                            matches!(item.kind, ion_session::ItemKind::Operator(_))
                                .then_some(item.id.seq)
                        }),
                    );
                    self.live_append = true;
                    self.live_dirty = false;
                }
                // The separator occupies a row in both search hits and viewport anchors.
                // The preceding group can change even without a new stream delta.
                let lead = rows.first_group().is_some_and(|group| {
                    let prev = if inline && group != ItemGroup::Tool {
                        Some(self.prev_visible_group)
                    } else {
                        last_group(self.transcript.items())
                    };
                    group.lead_blank(prev)
                });
                rows.set_lead(lead) || changed
            });
        if changed && let Some(search) = &mut self.search {
            search.live_changed();
        }
    }

    #[cfg(test)]
    pub(super) fn frame(&mut self, layout: &DockLayout) -> Frame {
        let (w, h) = self.size;
        self.update_search();
        self.frame_into(layout, Frame::new(w, h))
    }

    pub(super) fn frame_into(&mut self, layout: &DockLayout, mut frame: Frame) -> Frame {
        let w = self.size.0;
        let surface = self.surface();
        match surface {
            Surface::Log => {
                if let Some(log) = &mut self.log {
                    log.paint(&mut frame);
                }
                return frame;
            }
            Surface::Viewer => self.paint_viewer_header(&mut frame, layout.live.start),
            Surface::Draft | Surface::Picker => self.paint_dock(&mut frame, layout),
        }
        let n = layout.live.len();
        let pad = margin(w);
        if self.inline() {
            for (y, row) in layout.live.clone().zip(layout.inline_rows(&self.live_rows)) {
                frame.put_spans(pad, y, &row.spans, content_width(w));
            }
        } else {
            self.set_view_geometry();
            let hit = self.search.as_ref().and_then(super::history::Search::hit);
            let mut y = layout.live.start;
            let mut paint = |row: &crate::view::Row, marked| {
                frame.set_continuation(y, row.continuation, pad);
                frame.put_row(pad, y, &row.spans, marked);
                y += 1;
            };
            let items = self.transcript.items();
            if surface != Surface::Viewer
                && let Some(plan) = self.viewport.follow_window(items, &self.live_rows, n)
            {
                for row in self.live_rows.window_rows(&plan) {
                    paint(row, false);
                }
            } else {
                self.viewport
                    .visit(items, self.live_rows.slices(), n, hit, paint);
            }
            if surface == Surface::Draft
                && n != 0
                && self.transcript.items().is_empty()
                && y == layout.live.start
            {
                frame.put_spans(pad, y, &footer::header().spans, content_width(w));
            }
            if let Some(drag) = &self.drag {
                if drag.matches(&frame, &layout.live) {
                    frame.reverse(drag.range());
                } else {
                    self.drag = None;
                }
            }
            if let Some(msg) = self.copy_notice {
                let y = if surface == Surface::Viewer {
                    0
                } else {
                    self.size.1 - 1
                };
                frame.put_str(0, y, &" ".repeat(w.into()), DIM);
                frame.put_str(0, y, msg, BRAND);
            }
        }
        frame
    }

    pub(super) fn set_view_geometry(&mut self) {
        self.viewport.set_geometry(
            content_width(self.size.0),
            self.expanded(),
            self.thinking,
            self.tool_display,
        );
        self.viewport.inline_header = self.mode == crate::Mode::Inline && !self.inline();
    }

    fn viewer_header(&self) -> &str {
        self.workspace_notice.as_deref().unwrap_or(
            "History · Ctrl+Shift+F find · o output · r revise · Esc back · Ctrl+End follows",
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

    fn paint_viewer_header(&self, frame: &mut Frame, rows: u16) {
        let w = frame.size().0;
        let text = self.viewer_header();
        let header = rows - u16::from(self.search.is_some());
        let style = if self.workspace_notice.is_some() {
            WARN
        } else {
            DIM
        };
        for (y, r) in (0..header).zip(spans(text, w)) {
            frame.put_str(0, y, &text[r], style);
        }
        if let Some(search) = &self.search {
            frame.put_str(0, header, &search.header(w), BRAND);
        }
    }
}
