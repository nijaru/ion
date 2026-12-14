use std::ops::Range;

use super::{
    Mode, TuiApp,
    commands::{Choice, MenuKind},
    footer::Footer,
};
use crate::{
    Frame, Picker, Style,
    display::{clip, clip_left, spans, width},
    view::{
        ItemGroup, Row, last_group,
        style::{BORDER, BRAND, DIM, WARN},
    },
};

pub(super) struct DockLayout {
    pub live: Range<u16>,
    pub inline_rows: Vec<Row>,
    footer: Range<u16>,
    footer_rows: Vec<Row>,
    dock: Option<BottomDock>,
}

struct BottomDock {
    top: Option<u16>,
    bottom: Option<u16>,
    body: Body,
}

enum Body {
    Composer {
        input: Range<u16>,
        popup: Range<u16>,
        status_top: u16,
        status: Vec<Row>,
    },
    Picker {
        filter: Option<u16>,
        list: Range<u16>,
        description: Option<u16>,
    },
}

impl DockLayout {
    pub(super) fn input_len(&self) -> usize {
        match &self.dock {
            Some(BottomDock {
                body: Body::Composer { input, .. },
                ..
            }) => input.len(),
            _ => 0,
        }
    }

    pub(super) fn popup_len(&self) -> usize {
        if let Some(BottomDock {
            body: Body::Composer { popup, .. },
            ..
        }) = &self.dock
        {
            popup.len()
        } else {
            0
        }
    }
}

impl TuiApp {
    pub(super) fn dock_layout(&mut self) -> DockLayout {
        let (w, h) = self.size;
        let inline = self.mode == Mode::Inline;
        let lead = self.live_rows.has_content() && {
            let prev = if inline {
                Some(self.prev_visible_group)
            } else {
                last_group(self.transcript.items(), self.thinking)
            };
            ItemGroup::Message.lead_blank(prev)
        };
        self.live_rows.set_lead(lead);
        if self.mode == Mode::Viewer {
            return DockLayout {
                live: self.viewer_header_rows()..h,
                inline_rows: Vec::new(),
                footer: h..h,
                footer_rows: Vec::new(),
                dock: None,
            };
        }
        let framed = h >= 4;
        // Keep a publication row whenever the mandatory chrome and input leave room.
        let reserve = u16::from(inline);
        let mut y = h;
        let mut footer_rows = self
            .menu
            .as_ref()
            .filter(|_| h > 1)
            .map(|menu| Footer::hints(menu, w, h))
            .unwrap_or_default();
        if h > 1
            && (self.menu.is_none()
                || h >= 9
                    && self
                        .menu
                        .as_ref()
                        .is_some_and(|menu| menu.kind == MenuKind::Settings))
        {
            let footer_queued = if framed && self.menu.is_none() && self.activity_row(w).is_some() {
                0
            } else {
                self.queued()
            };
            footer_rows.extend(self.footer.lines(
                w,
                h,
                &self.usage,
                self.status_options,
                self.thinking,
                footer_queued,
            ));
        }
        let footer = take(&mut y, footer_rows.len() as u16);
        let (top, bottom, body) = if let Some(menu) = &self.menu {
            let room = y.saturating_sub(reserve + 1 + u16::from(framed));
            let filter = menu.filterable() && room >= 1;
            let room = room.saturating_sub(u16::from(filter));
            let describe = (matches!(menu.kind, MenuKind::Settings | MenuKind::Sessions)
                || menu.warning.is_some())
                && room > 0;
            let bottom = (framed && room > u16::from(describe)).then(|| take(&mut y, 1).start);
            let description = describe.then(|| take(&mut y, 1).start);
            let cap = y - u16::from(framed) - u16::from(filter);
            let n = menu.picker.len().clamp(1, Picker::<Choice>::MAX_VISIBLE) as u16;
            let list = take(&mut y, n.min(cap.saturating_sub(reserve).max(1)));
            let filter = filter.then(|| take(&mut y, 1).start);
            let top = framed.then(|| take(&mut y, 1).start);
            (
                top,
                bottom,
                Body::Picker {
                    filter,
                    list,
                    description,
                },
            )
        } else {
            let rule = u16::from(framed);
            let max = h.div_ceil(2).min(y - 2 * rule).max(1);
            let n = self.composer.visible_rows(usize::from(max)) as u16;
            let room = y - n - 2 * rule;
            let cap = if w > 2 {
                room.saturating_sub(reserve)
            } else {
                0
            };
            let popup = take(&mut y, (self.complete.len() as u16).min(cap));
            let bottom = framed.then(|| take(&mut y, 1).start);
            let input = take(&mut y, n);
            let top = framed.then(|| take(&mut y, 1).start);
            let status = self.status_rows(y.saturating_sub(reserve).min(6), framed);
            y -= status.len() as u16;
            let status_top = y;
            (
                top,
                bottom,
                Body::Composer {
                    input,
                    popup,
                    status_top,
                    status,
                },
            )
        };
        // Keep one breathing row between transcript / live output and the framed dock.
        if framed && y > reserve {
            y -= 1;
        }
        let (live, inline_rows) = if inline {
            let cap = usize::from(y.saturating_sub(reserve).min(6));
            let rows = self.inline_rows(cap);
            (y - rows.len() as u16..y, rows)
        } else {
            (0..y, Vec::new())
        };
        DockLayout {
            live,
            inline_rows,
            footer,
            footer_rows,
            dock: Some(BottomDock { top, bottom, body }),
        }
    }

    fn inline_rows(&self, cap: usize) -> Vec<Row> {
        if cap == 0 {
            return Vec::new();
        }
        let [live @ .., tools] = self.live_rows.slices();
        let preview = self.live_rows.has_single_tool_output();
        let tool_cap = if preview {
            tools.len().min(cap)
        } else {
            usize::from(!tools.is_empty())
        };
        let body = cap - tool_cap;
        let mut group = self.open_group_rows(body);
        let n = live.iter().map(|rows| rows.len()).sum::<usize>();
        let skip = n.saturating_sub(body - group.len());
        group.extend(live.into_iter().flatten().skip(skip).cloned());
        let room = cap - group.len();
        if preview && tools.len() > room {
            group.push(tools[0].clone());
            group.extend_from_slice(&tools[tools.len() + 1 - room..]);
        } else {
            group.extend(tools.iter().take(room).cloned());
        }
        group
    }

    pub(super) fn paint_dock(&mut self, frame: &mut Frame, layout: &DockLayout) {
        let Some(dock) = &layout.dock else { return };
        let w = frame.size().0;
        match &dock.body {
            Body::Composer {
                input,
                popup,
                status_top,
                status,
            } => {
                for (y, row) in (*status_top..).zip(status) {
                    frame.put_spans(0, y, &row.spans, w);
                }
                let (above, below) = self.paint_input(frame, input);
                if let Some(y) = dock.top {
                    let activity = if self.footer.fresh
                        && self.transcript.items().is_empty()
                        && !self.busy()
                        && self.composer.text().is_empty()
                        && status.is_empty()
                    {
                        self.footer.welcome(w)
                    } else {
                        self.activity_row(w - u16::from(above))
                    };
                    paint_rule(frame, y, activity, above.then_some("↑"));
                }
                if let Some(y) = dock.bottom {
                    let hint = self.queue_hint(w - u16::from(below));
                    paint_rule(frame, y, hint, below.then_some("↓"));
                }
                self.complete.paint(frame, popup.clone());
            }
            Body::Picker {
                filter,
                list,
                description,
            } => {
                let prefs = self.ui_prefs();
                let Some(menu) = &mut self.menu else { return };
                if let Some(y) = dock.top {
                    paint_rule(
                        frame,
                        y,
                        Some(Row::plain(clip(&menu.title(), w), DIM)),
                        None,
                    );
                }
                if let Some(y) = filter {
                    paint_filter(frame, *y, &menu.query);
                }
                let empty = menu.empty_text();
                menu.picker.paint_until(
                    frame,
                    0,
                    list.clone(),
                    menu.active.as_ref(),
                    Some(empty),
                    |id| match id {
                        Choice::Setting(setting) => Some(setting.value(prefs)),
                        _ => None,
                    },
                );
                if let Some(y) = description {
                    let (text, style) = menu
                        .warning
                        .as_deref()
                        .or(self.status.as_deref())
                        .map_or_else(
                            || (menu.description().unwrap_or_default(), DIM),
                            |err| (err, WARN),
                        );
                    let room = w.saturating_sub(2);
                    let text = if text.is_empty()
                        && let Some(Choice::Session(target)) = menu.picker.selected().map(|r| &r.id)
                    {
                        if menu.show_path {
                            clip_left(&target.path.to_string_lossy(), room)
                        } else {
                            let workspace = target.workspace.as_deref().unwrap_or("No workspace");
                            let rev = format!("Rev {} · ", target.rev.0);
                            let tail = clip_left(
                                workspace,
                                room.saturating_sub(rev.chars().count() as u16),
                            );
                            clip(&format!("{rev}{tail}"), room)
                        }
                    } else {
                        clip(text, room)
                    };
                    frame.put_str(2, *y, &text, style);
                }
                if let Some(y) = dock.bottom {
                    paint_rule(frame, y, None, None);
                }
            }
        }
        for (y, row) in layout.footer.clone().zip(&layout.footer_rows) {
            frame.put_spans(0, y, &row.spans, w);
        }
    }

    fn paint_input(&mut self, frame: &mut Frame, input: &Range<u16>) -> (bool, bool) {
        let w = frame.size().0;
        let margin = input_margin(w);
        let width = self.composer.wrap_width();
        let n = input.len();
        if margin != 0 {
            let style = match self.shell_draft() {
                Some((_, true)) => WARN,
                Some((_, false)) => DIM,
                None => BRAND,
            };
            frame.put_str(0, input.start, "›", style);
        }
        let rows = self.composer.layout();
        let start = rows.row.saturating_sub(n - 1).min(rows.ranges.len() - n);
        for (y, row) in input.clone().zip(&rows.ranges[start..start + n]) {
            frame.put_str_width(margin, y, &rows.text[row.clone()], Style::default(), width);
        }
        let x = (usize::from(margin) + rows.col).min(usize::from(w - 1));
        frame.set_cursor(Some((x as u16, input.start + (rows.row - start) as u16)));
        (start > 0, start + n < rows.ranges.len())
    }

    fn status_rows(&self, cap: u16, framed: bool) -> Vec<Row> {
        if cap == 0 {
            return Vec::new();
        }
        let w = self.size.0;
        let mut rows = Vec::new();
        for (s, style) in [
            (self.workspace_notice.as_deref(), WARN),
            (self.status.as_deref(), DIM),
        ] {
            if let Some(s) = s {
                rows.extend(spans(s, w).take(6).map(|r| Row::plain(&s[r], style)));
            }
        }
        let queued = self.queued();
        if self.passive {
            let mut row = Row::plain("Interrupted turn paused; type /recover to recover", DIM);
            if queued != 0 {
                row.push(&format!(" · {queued} queued"), DIM);
            }
            rows.push(row);
        } else if !framed && let Some(row) = self.activity_row(w) {
            rows.push(row);
        } else if queued != 0 && !self.stopping() && !self.compacting && self.active.is_none() {
            rows.push(Row::plain(format!("{queued} queued"), DIM));
        }
        rows.drain(..rows.len().saturating_sub(usize::from(cap)));
        let room = usize::from(cap) - rows.len();
        if room == 0 || !framed || self.size.1 < 9 {
            return rows;
        }
        if w < 18 || self.passive || self.stopping() {
            return rows;
        }
        let slots = room.min(4);
        let n = if queued > slots && slots > 1 {
            slots - 1
        } else {
            queued.min(slots)
        };
        for (mode, text) in self.previews().take(n) {
            let mut s = format!("{mode}: ");
            s.extend(
                text.chars()
                    .take(usize::from(w) + 1)
                    .map(|c| if c.is_control() { ' ' } else { c }),
            );
            rows.push(Row::plain(clip(&s, w), DIM));
        }
        if queued > n && n < slots {
            rows.push(Row::plain(format!("+{} more", queued - n), DIM));
        }
        rows
    }

    fn queue_hint(&self, w: u16) -> Option<Row> {
        if self.size.1 < 9 || self.passive || self.stopping() {
            return None;
        }
        let steering = self.active.is_some() && !self.operator && !self.compacting;
        let hints: &[&str] = match (steering, self.queued() > 0) {
            (true, true) => &[
                "Enter steer · Alt+Enter follow-up · Alt+Up recall",
                "Alt+Up recall",
            ],
            (true, false) => &["Enter steer · Alt+Enter follow-up"],
            (false, true) => &["Alt+Up recall"],
            _ => &[],
        };
        hints
            .iter()
            .find(|s| width(s, w) <= usize::from(w))
            .map(|s| Row::plain(*s, DIM))
    }
}

pub(super) fn input_margin(w: u16) -> u16 {
    if w >= 4 { 2 } else { 0 }
}

fn take(y: &mut u16, n: u16) -> Range<u16> {
    let end = *y;
    *y -= n;
    *y..end
}

fn paint_rule(frame: &mut Frame, y: u16, row: Option<Row>, marker: Option<&str>) {
    let w = frame.size().0 - u16::from(marker.is_some());
    if let Some(row) = row {
        let n = (width(&row.text(), w) as u16).min(w);
        let before = if w - n >= 6 { 4 } else { 0 };
        if before != 0 {
            frame.put_str(0, y, "───", BORDER);
        }
        frame.put_spans(before, y, &row.spans, n);
        let after = before + n;
        if w - after > 1 {
            frame.put_str(
                after + 1,
                y,
                &"─".repeat(usize::from(w - after - 1)),
                BORDER,
            );
        }
    } else {
        frame.put_str(0, y, &"─".repeat(usize::from(w)), BORDER);
    }
    if let Some(marker) = marker {
        frame.put_str(w, y, marker, DIM);
    }
}

fn paint_filter(frame: &mut Frame, y: u16, query: &str) {
    let w = frame.size().0;
    frame.put_str(0, y, "/", BRAND);
    let room = w.saturating_sub(3);
    let x = if query.is_empty() {
        frame.put_str(2, y, &clip("Type to filter…", w.saturating_sub(2)), DIM);
        2
    } else {
        let text = clip_left(query, room);
        frame.put_str_width(2, y, &text, Style::default(), room);
        2 + width(&text, room) as u16
    };
    frame.set_cursor(Some((x.min(w - 1), y)));
}

#[cfg(test)]
mod tests;
