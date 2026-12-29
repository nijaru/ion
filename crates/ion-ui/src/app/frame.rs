use super::{Frame, Paint, Surface, TuiApp, dock::DockLayout, footer};
use crate::{
    display::{content_width, margin, spans},
    view::{
        ItemGroup, LiveGeometry, last_group,
        style::{BRAND, DIM, WARN},
    },
};

impl TuiApp {
    pub(super) fn update_live(&mut self, paint: Paint) {
        let thinking = self.ui.thinking;
        let expanded = self.expanded();
        let geometry = LiveGeometry {
            width: content_width(self.ui.size.0),
            thinking,
            expanded,
        };
        let grouped = self.ui.tool_display.grouped;
        let inline = self.inline();
        let changed =
            self.session
                .viewport
                .reflow_live(&mut self.session.live_rows, |rows, open| {
                    let mut changed = false;
                    if paint == Paint::Stream || self.session.live_dirty || !rows.fits(geometry) {
                        let batch = open
                            .filter(|_| grouped)
                            .map(|b| (b, b.start == self.session.transcript.items().len()));
                        changed = rows.update_batch(
                            self.session.transcript.live(),
                            geometry,
                            self.session.live_append,
                            batch,
                            self.session.transcript.items().last().and_then(|item| {
                                matches!(item.kind, ion_session::ItemKind::Operator(_))
                                    .then_some(item.id.seq)
                            }),
                        );
                        self.session.live_append = true;
                        self.session.live_dirty = false;
                    }
                    // The separator occupies a row in both search hits and viewport anchors.
                    // The preceding group can change even without a new stream delta.
                    let lead = rows.first_group().is_some_and(|group| {
                        let prev = if inline && !thinking && group != ItemGroup::Tool {
                            Some(self.session.prev_visible_group)
                        } else {
                            last_group(self.session.transcript.items())
                        };
                        group.lead_blank(prev, expanded)
                    });
                    rows.set_lead(lead) || changed
                });
        if changed && let Some(search) = &mut self.session.search {
            search.live_changed();
        }
    }

    #[cfg(test)]
    pub(super) fn frame(&mut self, layout: &DockLayout) -> Frame {
        let (w, h) = self.ui.size;
        self.update_search();
        self.frame_into(layout, Frame::new(w, h))
    }

    pub(super) fn frame_into(&mut self, layout: &DockLayout, mut frame: Frame) -> Frame {
        let w = self.ui.size.0;
        let surface = self.surface();
        match surface {
            Surface::Log => {
                if let Some(log) = &mut self.session.log {
                    log.paint(&mut frame);
                }
                return frame;
            }
            Surface::Viewer => self.paint_viewer_header(&mut frame, layout.live.start),
            Surface::Draft | Surface::Picker => self.paint_dock(&mut frame, layout),
        }
        let n = layout.live.len();
        let pad = margin(w);
        if !self.inline() {
            self.set_view_geometry();
            let hit = self
                .session
                .search
                .as_ref()
                .and_then(super::history::Search::hit);
            let mut y = layout.live.start;
            let mut paint = |row: &crate::view::Row, marked| {
                frame.set_continuation(y, row.continuation, pad);
                frame.put_row(pad, y, &row.spans, marked);
                y += 1;
            };
            let items = self.session.transcript.items();
            let following = surface != Surface::Viewer && self.session.viewport.follow_tail();
            let live = &self.session.live_rows;
            let viewport = &mut self.session.viewport;
            let plan = if following {
                viewport.batch_window(items, live, n).or_else(|| {
                    (live.tool_height() > n).then(|| live.window(n, |_| Default::default()))
                })
            } else {
                None
            };
            if let Some(mut plan) = plan {
                let prefix = &items[..plan.batch_start.unwrap_or(items.len())];
                viewport.visit(
                    prefix,
                    [],
                    n - plan.height - plan.padding(n),
                    hit,
                    &mut paint,
                );
                for request in plan.requests.drain(..) {
                    viewport.artifacts.request(request);
                }
                for row in live.window_rows(&plan) {
                    paint(row, false);
                }
            } else {
                viewport.visit(items, live.slices(), n, hit, paint);
            }
            if surface == Surface::Draft
                && n != 0
                && self.session.transcript.items().is_empty()
                && y == layout.live.start
            {
                frame.put_spans(pad, y, &footer::header().spans, content_width(w));
            }
            if let Some(drag) = &self.session.drag {
                if drag.matches(&frame, &layout.live) {
                    frame.reverse(drag.range());
                } else {
                    self.session.drag = None;
                }
            }
            if let Some(msg) = self.session.copy_notice {
                let y = if surface == Surface::Viewer {
                    0
                } else {
                    self.ui.size.1 - 1
                };
                frame.put_str(0, y, &" ".repeat(w.into()), DIM);
                frame.put_str(0, y, msg, BRAND);
            }
        }
        frame
    }

    pub(super) fn set_view_geometry(&mut self) {
        let w = content_width(self.ui.size.0);
        if self.ui.mode == super::Mode::Viewer {
            self.session
                .viewport
                .set_history_geometry(w, self.ui.thinking);
        } else {
            self.session.viewport.set_geometry(
                w,
                self.session.expanded,
                self.ui.thinking,
                self.ui.tool_display,
            );
        }
    }

    pub(super) fn viewer_header_rows(&self) -> u16 {
        let search = u16::from(self.session.search.is_some());
        let available = self.ui.size.1.saturating_sub(search);
        let header = if let Some(notice) = &self.session.workspace_notice {
            spans(notice, self.ui.size.0)
                .take(usize::from(available.min(6)))
                .count() as u16
        } else {
            u16::from(search == 0)
        };
        header + search
    }

    fn paint_viewer_header(&self, frame: &mut Frame, rows: u16) {
        let w = frame.size().0;

        let header = rows - u16::from(self.session.search.is_some());
        if let Some(text) = &self.session.workspace_notice {
            for (y, r) in (0..header).zip(spans(text, w)) {
                frame.put_str(0, y, &text[r], WARN);
            }
        } else if header > 0 {
            frame.put_str(0, 0, &super::history::shortcuts::header(w), DIM);
        }
        if let Some(search) = &self.session.search {
            frame.put_str(0, header, &search.header(w), BRAND);
        }
    }
}
