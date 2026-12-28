mod plan;
mod shortcuts;

use std::ops::Range;

use ion_tui::layout::{BreakPolicy, graphemes, lines as visual_lines};

use super::{
    Surface, TuiApp,
    commands::{Choice, MenuScreen},
};
use crate::{
    Frame, Style,
    display::{clip, clip_left, content_width, margin, width},
    view::{
        LiveWindow, Row, flow,
        style::{BOLD, BORDER, BRAND, DIM, WARN},
    },
};

pub(super) struct DockLayout {
    pub live: Range<u16>,
    pub(super) preview: LiveWindow,
    image: Option<u16>,
    footer: Range<u16>,
    footer_rows: Vec<Row>,
    dock: Option<BottomDock>,
    status: Vec<Row>,
    status_top: u16,
}

struct BottomDock {
    top: Option<u16>,
    bottom: Option<u16>,
    body: Body,
    remaining: u16,
    keep: u16,
}

enum Body {
    Composer {
        input: Range<u16>,
        popup: Range<u16>,
        status_cap: u16,
    },
    Picker {
        context: Range<u16>,
        filter: Option<u16>,
        list: Range<u16>,
        description: Range<u16>,
        detail_lines: usize,
    },
}

impl DockLayout {
    pub(super) fn inline_rows<'a>(
        &'a self,
        live: &'a crate::view::LiveRows,
    ) -> impl Iterator<Item = &'a Row> {
        live.window_rows(&self.preview)
    }

    #[cfg(test)]
    pub(super) fn input_len(&self) -> usize {
        self.dock.as_ref().map_or(0, |dock| dock.draft_page().0)
    }

    #[cfg(test)]
    pub(super) fn popup_len(&self) -> usize {
        self.dock.as_ref().map_or(0, |dock| dock.draft_page().1)
    }
}

impl BottomDock {
    fn draft_page(&self) -> (usize, usize) {
        match &self.body {
            Body::Composer { input, popup, .. } => (input.len(), popup.len()),
            Body::Picker { .. } => (0, 0),
        }
    }

    fn choices(&self) -> usize {
        match &self.body {
            Body::Picker {
                list, detail_lines, ..
            } => list
                .len()
                .saturating_sub(detail_lines.saturating_sub(1))
                .max(1),
            Body::Composer { .. } => 0,
        }
    }
}

impl TuiApp {
    fn measure_dock(&mut self, compact: bool) -> (BottomDock, Vec<Row>, Option<u16>) {
        let (w, h) = self.size;
        let w = content_width(w);
        let notices = u16::from(self.warning.is_some())
            + u16::from(self.stalled_paste)
            + u16::from(self.transcript.queued_steers().len() > 0)
            + if w <= super::footer::PHONE {
                u16::from(self.workspace_notice.is_some())
                    + u16::from(self.status.is_some() || self.busy())
                    + 2 * u16::from(self.armed.is_some())
            } else {
                0
            };
        let reserve = u16::from(self.inline());
        let image = h > 1 && self.menu.is_none() && self.attachment.is_some();
        let decision = self
            .decision
            .as_ref()
            .filter(|_| self.menu.is_none() && h > 2 + u16::from(image));
        // Allocate decisions and attachment review before budgeting the footer.
        // Never truncate a two-row footer after it has split model and badges.
        let available = h.saturating_sub(u16::from(image) + u16::from(decision.is_some()));
        let room = available.saturating_sub(reserve + notices + 1);
        let mut footer_rows = match &self.menu {
            _ if h <= 1 => Vec::new(),
            Some(menu) => shortcuts::rows(menu, w, h, self.session.meta),
            None if room == 0 => Vec::new(),
            None => self.session.lines(
                w,
                available,
                &self.usage,
                self.status_options,
                self.queued(),
            ),
        };
        if let Some(prompt) = decision {
            footer_rows.insert(0, Row::plain(clip(&prompt.preview(), w), BOLD));
        }
        let image = image.then(|| h - footer_rows.len() as u16 - 1);
        let space = plan::Space {
            width: w,
            height: h,
            end: image.unwrap_or(h - footer_rows.len() as u16),
            reserve,
        };
        let dock = match &self.menu {
            Some(menu) => space.picker(menu, self.status.is_some()),
            None => space.draft(
                self.composer.visible_rows(usize::from(h)),
                self.complete.len(),
                self.live_rows.tool_height() != 0,
                notices,
                compact,
            ),
        };
        (dock, footer_rows, image)
    }

    pub(super) fn draft_page(&mut self) -> (usize, usize) {
        self.measure_dock(false).0.draft_page()
    }

    pub(super) fn prepare_picker_page(&mut self) {
        let page = self.measure_dock(false).0.choices();
        if let Some(menu) = &mut self.menu {
            menu.picker.reveal(page);
        }
    }

    pub(super) fn dock_layout(&mut self) -> DockLayout {
        let (w, h) = self.size;
        let mut layout = self.plan_dock(None);
        // Reflow happens *before* SIGWINCH. Once a live result crosses the top
        // of the primary screen neither ED nor reclaim can take it back. Budget
        // the whole suffix, including rules, the draft and the footer, for a
        // narrow pane. Keep the caret and latest output ahead of draft context.
        const NARROW: u16 = 32;
        if !self.inline()
            || self.live_rows.tool_height() == 0
            || w <= NARROW
            || (h - layout.live.start) * w.div_ceil(NARROW) <= h
        {
            return layout;
        }
        let mut frame = Frame::new(w, h);
        let mut compact = false;
        while !layout.live.is_empty() {
            frame = self.frame_into(&layout, frame);
            let cost = frame.reflow_rows(layout.live.start..h, NARROW);
            if cost <= usize::from(h) {
                break;
            }
            let mut cap = layout.live.len();
            if compact {
                let mut remaining = cost;
                for y in layout.live.clone() {
                    remaining -= frame.reflow_rows(y..y + 1, NARROW);
                    cap -= 1;
                    if remaining <= usize::from(h) {
                        break;
                    }
                }
            }
            compact = true;
            layout = self.plan_dock(Some(cap));
            frame.clear();
        }
        layout
    }

    fn plan_dock(&mut self, preview_limit: Option<usize>) -> DockLayout {
        let h = self.size.1;
        if matches!(self.surface(), Surface::Viewer | Surface::Log) {
            return DockLayout {
                live: self.viewer_header_rows()..h,
                preview: LiveWindow::default(),
                image: None,
                footer: h..h,
                footer_rows: Vec::new(),
                dock: None,
                status: Vec::new(),
                status_top: h,
            };
        }
        let (dock, footer_rows, image) = self.measure_dock(preview_limit.is_some());
        let footer = h - footer_rows.len() as u16..h;
        let mut y = dock.remaining;
        let keep = dock.keep;
        let framed = dock.top.is_some();
        let status = match &dock.body {
            Body::Composer {
                input,
                popup,
                status_cap,
            } => {
                let rows = self.composer.layout();
                self.draft_window
                    .reveal(rows.row, rows.ranges.len(), input.len());
                self.complete.reveal(popup.len());
                self.status_rows(*status_cap, framed)
            }
            Body::Picker { .. } => {
                if let Some(menu) = &mut self.menu {
                    menu.picker.reveal(dock.choices());
                }
                Vec::new()
            }
        };
        // Queue previews belong to the transcript, not the input frame.
        // Never displace a preview or the inline publication row for a gap.
        if framed
            && (self.queued() > 0 || self.transcript.queued_steers().len() > 0)
            && !status.is_empty()
            && status.len() < usize::from(y.saturating_sub(keep))
        {
            y -= 1;
        }
        y -= status.len() as u16;
        let status_top = y;

        // Keep one breathing row between transcript / live output and the framed dock.
        if framed && y > keep {
            y -= 1;
        }
        let (live, preview) = if self.inline() {
            let cap = usize::from(y.saturating_sub(1)).min(preview_limit.unwrap_or(usize::MAX));
            let mut preview = self.inline_window(cap);
            if !self.recent.releasing
                && (self.expanded || self.next_item < self.transcript.items().len())
            {
                self.set_view_geometry();
                let floor = self.publication.as_ref().map_or(self.next_item, |p| p.end);
                self.viewport
                    .hold_inline(self.transcript.items(), floor, cap, &mut preview);
            }
            (y - preview.height as u16..y, preview)
        } else {
            (0..y, LiveWindow::default())
        };
        DockLayout {
            live,
            preview,
            image,
            footer,
            footer_rows,
            dock: Some(dock),
            status,
            status_top,
        }
    }

    fn inline_window(&self, cap: usize) -> LiveWindow {
        self.live_rows
            .window(cap, |room| self.open_group_rows(room))
    }

    fn composer_rule(&self) -> Style {
        use crate::view::style::{ACCENT, CODE, LINK};
        use ion_ai::Effort;
        if self.shell_draft().is_some() {
            return WARN;
        }
        match self.session.settings.as_ref().and_then(|s| s.effort) {
            Some(Effort::Off) => BORDER,
            Some(Effort::Minimal) => DIM,
            Some(Effort::Low) => Style {
                underline: false,
                ..LINK
            },
            None | Some(Effort::Medium) => ACCENT,
            Some(Effort::High) => CODE,
            Some(Effort::XHigh | Effort::Max) => Style { bold: true, ..CODE },
        }
    }

    pub(super) fn paint_dock(&mut self, frame: &mut Frame, layout: &DockLayout) {
        let Some(dock) = &layout.dock else { return };
        let w = frame.size().0;
        let pad = margin(w);
        match &dock.body {
            Body::Composer { input, popup, .. } => {
                for (y, row) in (layout.status_top..).zip(&layout.status) {
                    frame.put_spans(pad, y, &row.spans, content_width(w));
                }
                self.paint_input(frame, input);
                let rule = self.composer_rule();
                if let Some(y) = dock.top {
                    paint_rule(frame, y, rule, self.activity_row(w));
                }
                if let Some(y) = dock.bottom {
                    let literal = self
                        .composer
                        .literal()
                        .then(|| Row::plain("Literal text", DIM));
                    paint_rule(frame, y, rule, literal);
                }
                self.complete.paint(frame, popup.clone());
                if let (Some(image), Some(y)) = (&mut self.attachment, layout.image) {
                    image.paint(frame, y);
                }
            }
            Body::Picker {
                context,
                filter,
                list,
                description,
                detail_lines,
            } => {
                let prefs = self.ui_prefs();
                let lock = self
                    .menu
                    .as_ref()
                    .and_then(|menu| match menu.picker.selected()?.id {
                        Choice::Setting(setting) => setting.lock_reason(self),
                        _ => None,
                    });
                let Some(menu) = &mut self.menu else { return };
                if let Some(y) = dock.top {
                    paint_rule(
                        frame,
                        y,
                        BORDER,
                        Some(Row::plain(clip(&menu.heading(w), w), BOLD)),
                    );
                }
                if let Some(request) = menu.screen.request_mut() {
                    request.view.paint(frame, context.clone());
                }
                if let Some(y) = filter {
                    paint_filter(frame, *y, menu);
                }
                let empty = menu.empty_text();
                if matches!(menu.screen, MenuScreen::Settings) {
                    menu.paint_settings(frame, list.clone(), prefs, &self.catalog.active());
                } else if matches!(menu.screen, MenuScreen::Providers) {
                    menu.paint_providers(frame, list.clone());
                } else if menu.screen.model_list().is_some() {
                    super::model_list::paint(frame, menu, list.clone());
                } else if *detail_lines > 1 {
                    paint_details(frame, menu, list.clone(), *detail_lines);
                } else {
                    menu.picker.paint_until(
                        frame,
                        pad,
                        list.clone(),
                        menu.active.as_ref(),
                        Some(empty),
                    );
                }
                if !description.is_empty() {
                    let room = content_width(w).saturating_sub(2);
                    if menu.warning.is_none()
                        && self.status.is_none()
                        && let Some(staged) = menu.staged()
                    {
                        for (y, line) in description.clone().zip(staged.lines(
                            &menu.screen,
                            room,
                            description.len(),
                        )) {
                            frame.put_str(pad + 2, y, &line, DIM);
                        }
                    } else {
                        let context = menu.picker.selected().and_then(|r| match &r.id {
                            Choice::Model(id) => {
                                let explain_default =
                                    w < 36 && menu.screen.default_model() == Some(&r.id);
                                menu.screen.model_list()?.detail(id, explain_default)
                            }
                            _ => None,
                        });
                        let (text, style) = if let Some(warning) = &menu.warning {
                            (warning.as_str(), WARN)
                        } else if let Some(status) = &self.status {
                            let style = if matches!(menu.screen, MenuScreen::Models(_)) {
                                DIM
                            } else {
                                WARN
                            };
                            (status.as_str(), style)
                        } else {
                            let detail = lock.or(context.as_deref()).or_else(|| menu.description());
                            (detail.unwrap_or_default(), DIM)
                        };
                        let text = if text.is_empty()
                            && let Some(Choice::Session(target)) =
                                menu.picker.selected().map(|r| &r.id)
                        {
                            if matches!(&menu.screen, MenuScreen::Sessions(b) if b.show_path) {
                                clip_left(&target.path.to_string_lossy(), room)
                            } else {
                                let workspace =
                                    target.workspace.as_deref().unwrap_or("No workspace");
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
                        frame.put_str(pad + 2, description.start, &text, style);
                    }
                }
                if let Some(y) = dock.bottom {
                    paint_rule(frame, y, BORDER, None);
                }
            }
        }
        for (y, row) in layout.footer.clone().zip(&layout.footer_rows) {
            frame.put_spans(pad, y, &row.spans, content_width(w));
        }
    }

    fn paint_input(&mut self, frame: &mut Frame, input: &Range<u16>) {
        let w = frame.size().0;
        let margin = margin(w);
        let width = self.composer.wrap_width();
        let n = input.len();
        let rows = self.composer.layout();
        let start = self.draft_window.range(rows.ranges.len(), n).start;
        if margin > 0 {
            if start > 0 {
                frame.put_str(0, input.start, "↑", DIM);
            }
            if start + n < rows.ranges.len() {
                frame.put_str(0, input.end - 1, "↓", DIM);
            }
        }
        for (y, row) in input.clone().zip(&rows.ranges[start..start + n]) {
            frame.put_str_width(margin, y, &rows.text[row.clone()], Style::default(), width);
        }
        let x = (usize::from(margin) + rows.col).min(usize::from(w - 1));
        frame.set_cursor(Some((x as u16, input.start + (rows.row - start) as u16)));
    }

    pub(super) const PASTE_HINT: &str = "Receiving paste… · Ctrl+C to discard";

    fn status_rows(&self, cap: u16, framed: bool) -> Vec<Row> {
        if cap == 0 {
            return Vec::new();
        }
        let w = content_width(self.size.0);
        // Reserve the confirmation that owns the next key. A long workspace
        // warning must still leave the first line of any failure visible.
        let confirm: Vec<_> = self
            .armed
            .into_iter()
            .flat_map(|armed| {
                let prompt = armed.prompt();
                flow(prompt, w).map(move |r| Row::plain(&prompt[r], BOLD))
            })
            .take(usize::from(cap))
            .collect();
        let limit = usize::from(cap) - confirm.len();
        let mut rows = Vec::new();
        if self.stalled_paste {
            rows.extend(
                flow(Self::PASTE_HINT, w)
                    .take(2)
                    .map(|r| Row::plain(&Self::PASTE_HINT[r], WARN)),
            );
        }
        let queued = self.queued();
        if self.phase() == super::turns::Phase::Paused {
            let mut hint = if self.operator {
                "Command interrupted · /recover records an unknown outcome without rerunning it"
                    .to_owned()
            } else {
                "Interrupted turn paused; type /recover to recover".to_owned()
            };
            if queued != 0 {
                hint.push_str(&format!(" · {queued} queued"));
            }
            rows.extend(flow(&hint, w).take(3).map(|r| Row::plain(&hint[r], DIM)));
        } else if !framed && let Some(row) = self.activity_row(w) {
            rows.push(row);
        }
        // State and recovery outrank feedback. Leave a line for a committed
        // steer even when a long notice would otherwise fill the dock.
        let accepted = self.transcript.queued_steers();
        let reserve = usize::from(accepted.len() != 0);
        for (text, style, keep) in [
            (
                self.workspace_notice.as_ref(),
                WARN,
                usize::from(self.warning.is_some() || self.status.is_some()),
            ),
            (self.warning.as_ref(), WARN, 0),
            (self.status.as_ref(), DIM, 0),
        ] {
            if let Some(s) = text {
                let room = limit.saturating_sub(rows.len() + keep + reserve);
                rows.extend(
                    flow(s, w)
                        .take(room.max(usize::from(style == WARN)))
                        .map(|r| Row::plain(&s[r], style)),
                );
            }
        }
        rows.truncate(limit);
        rows.extend(confirm);
        let room = usize::from(cap) - rows.len();
        let editable = if framed && self.size.1 >= 9 && w >= 18 {
            queued
        } else {
            0
        };
        let total = accepted.len() + editable;
        if room == 0 || total == 0 {
            return rows;
        }
        let overflow = usize::from(total > room && room > 1);
        let slots = (room - overflow).min(3);
        let n = total.min(slots);
        // Give a single pending message two lines. With multiple messages
        // prioritize seeing each one over wrapping the first.
        let lines = if total == 1 { slots.min(2) } else { 1 };
        // Only presentation combines these streams. Neither the badge nor
        // withdrawal may include the journal's deferred messages.
        let committed = accepted.map(|msg| {
            let text = msg
                .parts
                .iter()
                .find_map(ion_ai::ContentPart::text)
                .unwrap_or_default();
            ("Accepted: ", text, BRAND)
        });
        let pending = self.queue().map(|entry| {
            let (prefix, text) = entry.preview(self.size.0);
            (prefix, text, DIM)
        });
        for (prefix, text, style) in committed.chain(pending).take(n) {
            let w = w.saturating_sub(prefix.len() as u16);
            // Bound the preview without cutting a combining sequence or
            // treating every scalar of a joined emoji as a separate cell.
            let preview: String = graphemes(text)
                .take(usize::from(w) * lines + 1)
                .map(|(_, g)| match g {
                    "\r" => "",
                    "\n" | "\r\n" if lines > 1 => "\n",
                    _ if g.chars().any(char::is_control) => " ",
                    _ => g,
                })
                .collect();
            for (i, part) in visual_lines(&preview, w, BreakPolicy::Prose)
                .take(lines)
                .enumerate()
            {
                let line = &preview[part.range];
                let text = if i + 1 == lines && part.continues {
                    clip(&format!("{line}…"), w)
                } else {
                    line.to_owned()
                };
                let indent = if i == 0 {
                    prefix.to_owned()
                } else {
                    " ".repeat(prefix.len())
                };
                let mut row = Row::plain(indent, style);
                row.push(&text, DIM);
                rows.push(row);
            }
        }
        if total > n && rows.len() < usize::from(cap) {
            rows.push(Row::plain(format!("+{} more", total - n), DIM));
        }
        rows
    }
}

fn paint_rule(frame: &mut Frame, y: u16, style: Style, row: Option<Row>) {
    let w = frame.size().0;
    if let Some(row) = row {
        let n = (width(&row.text(), w) as u16).min(w);
        let before = if w - n >= 6 { 4 } else { 0 };
        if before != 0 {
            frame.put_str(0, y, "───", style);
        }
        frame.put_spans(before, y, &row.spans, n);
        let after = before + n;
        if w - after > 1 {
            frame.put_str(after + 1, y, &"─".repeat(usize::from(w - after - 1)), style);
        }
    } else {
        frame.put_str(0, y, &"─".repeat(usize::from(w)), style);
    }
}

fn paint_details(frame: &mut Frame, menu: &super::commands::Menu, area: Range<u16>, lines: usize) {
    let w = frame.size().0;
    let pad = margin(w);
    let room = content_width(w).saturating_sub(2).max(1);
    let lines = lines.min(area.len());
    let selected = menu.picker.selected().map(|row| &row.id);
    let mut y = area.start;
    for row in menu.picker.visible() {
        if Some(&row.id) == selected {
            frame.put_str(pad, y, "›", BRAND);
            for (i, range) in crate::view::flow(&row.label, room).take(lines).enumerate() {
                let text = if i + 1 == lines {
                    clip(&row.label[range.start..], room)
                } else {
                    row.label[range].to_owned()
                };
                frame.put_str(pad + 2, y, &text, crate::view::style::SELECT);
                y += 1;
            }
        } else {
            frame.put_str(pad + 2, y, &clip(&row.label, room), Style::default());
            y += 1;
        }
    }
}

fn paint_filter(frame: &mut Frame, y: u16, menu: &super::commands::Menu) {
    let w = frame.size().0;
    let mut x = margin(w);
    let reply;
    let query = if matches!(menu.screen, MenuScreen::Question(_)) {
        x += 2;
        if !menu.query.is_empty() && w >= 20 {
            frame.put_str(x, y, "Reply: ", DIM);
            x += 7;
        }
        reply = super::commands::decision::prose(&menu.query);
        &reply
    } else {
        &menu.query
    };
    let room = w.saturating_sub(x + 1);
    let text = clip_left(query, room);
    if query.is_empty() {
        frame.put_str(x, y, &clip(menu.placeholder(), room), DIM);
    } else {
        frame.put_str_width(x, y, &text, Style::default(), room);
    }
    frame.set_cursor(Some((
        (x + width(&text, room) as u16).min(w.saturating_sub(1)),
        y,
    )));
}

#[cfg(test)]
mod tests;
