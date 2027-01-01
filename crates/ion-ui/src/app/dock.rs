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
    display::{clip, clip_left, clip_middle, content_width, margin, width},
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

// A reflow probe draws the same cells, but only a real frame may scroll
// the editor or stage a file/image for confirmation.
struct DraftPaint {
    window: crate::list::Window,
    popup: super::complete::Page,
    image: Option<bool>,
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

    pub(super) fn input_len(&self) -> usize {
        match self.dock.as_ref().map(|dock| &dock.body) {
            Some(Body::Composer { input, .. }) => input.len(),
            _ => 0,
        }
    }

    pub(super) fn popup_len(&self) -> usize {
        match self.dock.as_ref().map(|dock| &dock.body) {
            Some(Body::Composer { popup, .. }) => popup.len(),
            _ => 0,
        }
    }

    fn paint_footer(&self, frame: &mut Frame) {
        let w = frame.size().0;
        for (y, row) in self.footer.clone().zip(&self.footer_rows) {
            frame.put_spans(margin(w), y, &row.spans, content_width(w));
        }
    }
}

impl BottomDock {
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
    pub(super) fn draft_layout(&mut self) -> DockLayout {
        // A key can follow a resize or a new tool before the next paint.
        self.update_live(super::Paint::Immediate);
        self.dock_layout()
    }

    pub(super) fn prepare_picker_page(&mut self) {
        let layout = self.dock_layout();
        if let (Some(dock), Some(menu)) = (layout.dock, &mut self.session.menu) {
            menu.picker.reveal(dock.choices());
        }
    }

    pub(super) fn dock_layout(&mut self) -> DockLayout {
        let (w, h) = self.ui.size;
        let rows = match self.surface() {
            Surface::Viewer | Surface::Log => {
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
            Surface::Picker => 0,
            Surface::Draft => self.ui.composer.visible_rows(usize::from(h)),
        };
        let mut layout = self.plan_dock(rows, false);
        if !self.inline() {
            return layout;
        }
        self.project_inline(&mut layout, usize::MAX);
        // Disclosure of committed history alone shouldn't compact the draft.
        // For provisional output, budget the entire suffix for a narrow,
        // 24-line pane. Both axes can shrink before SIGWINCH, and ED cannot
        // retract any rows the terminal has already moved into scrollback.
        let (width, height) = (w.min(32), h.min(24));
        if self.session.live_rows.len() == 0
            || layout.live.is_empty()
            || (h - layout.live.start) * w.div_ceil(width) <= height
        {
            return layout;
        }
        let mut frame = Frame::new(w, h);
        // If the entire draft is visible, try dropping only the rules before
        // scrolling it. Already scrolled drafts can go straight to the caret.
        let full_draft = (layout.input_len() == rows && rows > 2).then_some(rows);
        let mut compact = full_draft.into_iter().chain([2]);
        while !layout.live.is_empty() {
            self.draw_draft(&mut frame, &layout);
            let Some(mut cap) = layout.fit_reflow(&frame, width, height) else {
                break;
            };
            if let Some(limit) = compact.next() {
                // Try the same preview with less chrome before cutting live rows.
                cap = layout.live.len();
                layout = self.plan_dock(rows.min(limit), true);
            }
            self.project_inline(&mut layout, cap);
            frame.clear();
        }
        layout
    }

    fn inline_window(&self, cap: usize) -> LiveWindow {
        self.session
            .live_rows
            .window(cap, |room| self.open_group_rows(room))
    }

    fn project_inline(&mut self, layout: &mut DockLayout, limit: usize) {
        let end = layout.live.end;
        let cap = usize::from(end.saturating_sub(1)).min(limit);
        self.set_view_geometry();
        let session = &mut self.session;
        let mut preview = session
            .viewport
            .batch_window(session.transcript.items(), &session.live_rows, cap)
            .unwrap_or_else(|| self.inline_window(cap));
        let padding = preview.padding(cap);
        if !self.session.recent.releasing
            && (self.session.expanded
                || self.session.next_item < self.session.transcript.items().len())
        {
            let session = &mut self.session;
            let floor = session
                .publication
                .as_ref()
                .map_or(session.next_item, |p| p.end);
            session.viewport.hold_inline(
                session.transcript.items(),
                floor,
                cap - padding,
                &mut preview,
            );
        }
        layout.live.start = end - (preview.height + padding) as u16;
        layout.preview = preview;
    }

    fn composer_rule(&self) -> Style {
        use crate::view::style::{ACCENT, CODE, LINK};
        use ion_ai::Effort;
        if self.shell_draft().is_some() {
            return WARN;
        }
        match self
            .session
            .snapshot
            .settings
            .as_ref()
            .and_then(|s| s.effort)
        {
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

    fn startup_hint(&self, w: u16) -> Option<&'static str> {
        if self.busy()
            || !self.ui.composer.text().is_empty()
            || !self.session.transcript.items().is_empty()
            || self.session.transcript.rev() < self.session.replay_through
            || self.session.attachment.is_some()
            || self.ui.status.is_some()
        {
            return None;
        }
        let hints: &[&str] = if self.session.snapshot.settings.as_ref()?.model_available {
            &[
                "Enter send · / commands · Ctrl+L model",
                "/ commands · Ctrl+L model",
                "/ commands",
            ]
        } else {
            &["Set up a model: /providers", "/providers"]
        };
        hints
            .iter()
            .copied()
            .find(|s| s.chars().count() + 6 <= usize::from(w))
    }

    fn draw_draft(&mut self, frame: &mut Frame, layout: &DockLayout) -> Option<DraftPaint> {
        let dock = layout.dock.as_ref()?;
        let Body::Composer { input, popup, .. } = &dock.body else {
            return None;
        };
        let w = frame.size().0;
        for (y, row) in (layout.status_top..).zip(&layout.status) {
            frame.put_spans(margin(w), y, &row.spans, content_width(w));
        }
        let window = self.paint_input(frame, input);
        let rule = self.composer_rule();
        if let Some(y) = dock.top {
            paint_rule(frame, y, rule, self.activity_row(w));
        }
        if let Some(y) = dock.bottom {
            let hint = if self.ui.composer.literal() {
                Some("Literal text")
            } else {
                self.delivery_hint(w).or_else(|| self.startup_hint(w))
            };
            paint_rule(frame, y, rule, hint.map(|text| Row::plain(text, DIM)));
        }
        let popup = self.session.complete.paint(frame, popup.clone());
        let image = self
            .session
            .attachment
            .as_ref()
            .zip(layout.image)
            .map(|(image, y)| image.paint(frame, y));
        layout.paint_footer(frame);
        if self.inline() {
            for (y, row) in layout
                .live
                .clone()
                .zip(layout.inline_rows(&self.session.live_rows))
            {
                frame.put_spans(margin(w), y, &row.spans, content_width(w));
            }
        }
        Some(DraftPaint {
            window,
            popup,
            image,
        })
    }

    pub(super) fn paint_dock(&mut self, frame: &mut Frame, layout: &DockLayout) {
        let Some(dock) = &layout.dock else { return };
        let w = frame.size().0;
        let pad = margin(w);
        if let Some(draft) = self.draw_draft(frame, layout) {
            self.session.draft_window = draft.window;
            self.session.complete.commit(frame, draft.popup);
            if let (Some(image), Some(visible)) = (&mut self.session.attachment, draft.image) {
                image.commit(frame, visible);
            }
        } else if let Body::Picker {
            context,
            filter,
            list,
            description,
            detail_lines,
        } = &dock.body
        {
            let prefs = self.ui_prefs();
            let lock =
                self.session
                    .menu
                    .as_ref()
                    .and_then(|menu| match menu.picker.selected()?.id {
                        Choice::Setting(setting) => setting.lock_reason(self),
                        _ => None,
                    });
            let Some(menu) = &mut self.session.menu else {
                return;
            };
            menu.picker.reveal(dock.choices());
            let heading = dock.top.is_some_and(|y| {
                let title = menu.heading(w);
                let text = clip(&title, w);
                let visible = text == title;
                let mut heading = Row::plain(text, BOLD);
                if matches!(menu.screen, MenuScreen::Handoff(_)) && list.len() < menu.picker.len() {
                    // Before explicit selection the window shows the first option.
                    let (i, n) = menu.picker.position().unwrap_or((1, menu.picker.len()));
                    let count = format!(" ({i}/{n})");
                    if width(&title, w) + count.len() <= usize::from(w) {
                        heading.push(&count, DIM);
                    }
                }
                paint_rule(frame, y, BORDER, Some(heading));
                visible
            });
            if let Some(request) = menu.screen.request_mut() {
                request.view.paint(frame, context.clone());
            } else if let MenuScreen::Handoff(h) = &mut menu.screen
                && let Some(view) = &mut h.view
            {
                view.paint(frame, context.clone());
            }
            let input = filter.is_some_and(|y| paint_filter(frame, y, menu));
            let room = content_width(w).saturating_sub(2);
            let detail =
                !description.is_empty() && menu.warning.is_none() && self.ui.status.is_none();
            let ready = (menu.query.is_empty() || input)
                && (menu.warning.is_none() || !description.is_empty())
                && (!menu.requires_detail() || detail)
                && match &menu.screen {
                    MenuScreen::Handoff(h) => {
                        heading
                            && width(h.detail(room), room) <= usize::from(room)
                            && (h.view.is_none() || !context.is_empty())
                    }
                    MenuScreen::Discard(_) | MenuScreen::Manage(_) | MenuScreen::ManageAgent(_) => {
                        dock.top.is_some()
                    }
                    MenuScreen::Question(_) | MenuScreen::Review(_) => !context.is_empty(),
                    MenuScreen::ControlInput => input,
                    _ => true,
                };
            let empty = menu.empty_text();
            if matches!(menu.screen, MenuScreen::Settings) {
                menu.paint_settings(
                    frame,
                    list.clone(),
                    ready,
                    prefs,
                    &self.ui.catalog.active(),
                    self.ui.search_settings.as_ref(),
                );
            } else if matches!(menu.screen, MenuScreen::Providers) {
                menu.paint_providers(frame, list.clone(), ready);
            } else if menu.screen.model_list().is_some() {
                super::model_list::paint(frame, menu, list.clone(), ready);
            } else if *detail_lines > 1 {
                paint_details(frame, menu, list.clone(), *detail_lines);
            } else {
                menu.picker.paint_until(
                    frame,
                    pad,
                    list.clone(),
                    menu.active.as_ref(),
                    Some(empty),
                    ready,
                );
            }
            if !description.is_empty() {
                let notice = menu.warning.as_deref().map(|w| (w, WARN)).or_else(|| {
                    let style = if matches!(menu.screen, MenuScreen::Models(_) | MenuScreen::Speed)
                    {
                        DIM
                    } else {
                        WARN
                    };
                    self.ui.status.as_deref().map(|s| (s, style))
                });
                if let Some(id) = menu.elided_model(room) {
                    let mut lines = description.clone();
                    if let Some((text, style)) = notice
                        && let Some(y) = lines.next_back()
                    {
                        frame.put_str(pad + 2, y, &clip(text, room), style);
                    }
                    let end = lines.end;
                    for (y, range) in lines.zip(crate::display::spans(id, room)) {
                        let line = if y + 1 == end {
                            clip(&id[range.start..], room)
                        } else {
                            id[range].to_owned()
                        };
                        frame.put_str(pad + 2, y, &line, DIM);
                    }
                } else if detail && let Some(staged) = menu.staged() {
                    frame.put_str(
                        pad + 2,
                        description.start,
                        &staged.detail(&menu.screen, room),
                        DIM,
                    );
                } else {
                    let context = menu.picker.selected().and_then(|r| match &r.id {
                        Choice::Model(id) => {
                            let explain_default =
                                w < 36 && menu.screen.default_model() == Some(&r.id);
                            menu.screen.model_list()?.detail(id, explain_default)
                        }
                        _ => None,
                    });
                    let (text, style) = notice.unwrap_or_else(|| {
                        let detail = lock
                            .or(context.as_deref())
                            .or_else(|| menu.description(room));
                        (detail.unwrap_or_default(), DIM)
                    });
                    if description.len() > 1 {
                        let lines: Vec<_> =
                            flow(text, room.max(1)).take(description.len()).collect();
                        let start = description.end - lines.len() as u16;
                        for (y, range) in (start..description.end).zip(lines) {
                            if y + 1 == description.end && range.end < text.len() {
                                frame.put_str(pad + 2, y, &clip(&text[range.start..], room), style);
                            } else {
                                frame.put_str(pad + 2, y, &text[range], style);
                            }
                        }
                    } else {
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
            }
            if let Some(y) = dock.bottom {
                paint_rule(frame, y, BORDER, None);
            }
            if ready {
                layout.paint_footer(frame);
            } else if !layout.footer.is_empty() {
                frame.put_str(
                    pad,
                    layout.footer.start,
                    &clip("Enlarge to confirm · Esc", content_width(w)),
                    WARN,
                );
            }
        }
    }

    fn paint_input(&mut self, frame: &mut Frame, input: &Range<u16>) -> crate::list::Window {
        let w = frame.size().0;
        let margin = margin(w);
        let width = self.ui.composer.wrap_width();
        let n = input.len();
        let rows = self.ui.composer.layout();
        let mut window = self.session.draft_window;
        let start = window.reveal(rows.row, rows.ranges.len(), n).start;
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
        window
    }

    pub(super) const PASTE_HINT: &str = "Receiving paste… · Ctrl+C to discard";

    fn recovery_hint(&self, w: u16, lines: usize) -> String {
        let (full, compact, short) = if self.session.operator {
            (
                "Command interrupted · /recover records an unknown outcome without rerunning it",
                "Outcome unknown · /recover won’t rerun it",
                "/recover · no rerun",
            )
        } else {
            (
                "Interrupted turn paused; type /recover to recover",
                "Turn paused · /recover",
                "Paused · /recover",
            )
        };
        let queued = self.queued();
        if queued != 0 {
            let hint = format!("{full} · {queued} queued");
            if flow(&hint, w).nth(lines).is_none() {
                return hint;
            }
        }
        // A partial explanation can omit the action or cut off the no-rerun
        // guarantee. Pick a complete hint before wrapping it into rows.
        [full, compact, short]
            .into_iter()
            .find(|text| flow(text, w).nth(lines).is_none())
            .unwrap_or("/recover")
            .to_owned()
    }

    fn status_rows(&self, cap: u16, framed: bool) -> Vec<Row> {
        if cap == 0 {
            return Vec::new();
        }
        let w = content_width(self.ui.size.0);
        let confirm: Vec<_> = self
            .session
            .armed
            .into_iter()
            .flat_map(|armed| {
                let prompt = armed.prompt();
                flow(prompt, w).map(move |r| Row::plain(&prompt[r], BOLD))
            })
            .take(usize::from(cap))
            .collect();
        // A confirmation owns the next key, and an accepted steer isn't
        // editable. Budget those before wrapping anything else. In a squeeze
        // the current failure and action take precedence over workspace context.
        let accepted = self.session.transcript.queued_steers();
        let limit =
            (usize::from(cap) - confirm.len()).saturating_sub(usize::from(accepted.len() != 0));
        let failure = usize::from(self.session.warning.is_some());
        let feedback = usize::from(self.ui.status.is_some());
        let context = feedback + usize::from(self.session.workspace_notice.is_some());
        let spare = limit.saturating_sub(failure);
        // Reserve one line for each notice where possible, leaving at least
        // one for the active operation if it needs one.
        let hints = spare - context.min(spare.saturating_sub(1));
        let mut rows = Vec::new();
        if self.session.stalled_paste {
            rows.extend(
                flow(Self::PASTE_HINT, w)
                    .take(hints.min(2))
                    .map(|r| Row::plain(&Self::PASTE_HINT[r], WARN)),
            );
        }
        let queued = self.queued();
        let remaining = hints - rows.len();
        if remaining > 0 && self.phase() == super::turns::Phase::Paused {
            let lines = remaining.min(3);
            let hint = self.recovery_hint(w, lines);
            rows.extend(
                flow(&hint, w)
                    .take(lines)
                    .map(|r| Row::plain(&hint[r], DIM)),
            );
        } else if remaining > 0
            && !framed
            && let Some(row) = self.activity_row(w)
        {
            rows.push(row);
        }
        // Show the response to the last key before spending a row on a
        // persistent workspace notice, but never at the expense of a failure.
        let feedback = feedback.min((limit - rows.len()).saturating_sub(failure));
        for (text, style, workspace, keep) in [
            (
                self.session.workspace_notice.as_ref(),
                WARN,
                true,
                failure + feedback,
            ),
            (self.session.warning.as_ref(), WARN, false, feedback),
            (self.ui.status.as_ref(), DIM, false, 0),
        ] {
            if let Some(s) = text {
                let lines = (limit - rows.len()).saturating_sub(keep);
                for (i, r) in flow(s, w).take(lines).enumerate() {
                    if style == WARN && i + 1 == lines && r.end < s.len() {
                        let rest = &s[r.start..];
                        let warning = if workspace {
                            clip_workspace(rest, w)
                        } else {
                            clip_middle(rest, w)
                        };
                        rows.push(Row::plain(warning, style));
                    } else {
                        rows.push(Row::plain(&s[r], style));
                    }
                }
            }
        }
        rows.extend(confirm);
        let room = usize::from(cap) - rows.len();
        let editable = if framed && self.ui.size.1 >= 9 && w >= 18 {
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
            let (prefix, text) = entry.preview(self.ui.size.0);
            (prefix, text, DIM)
        });
        for (prefix, text, style) in committed.chain(pending).take(n) {
            let w = w.saturating_sub(prefix.len() as u16);
            // Bound the preview without cutting a combining sequence or
            // treating every scalar of a joined emoji as a separate cell.
            let mut source = graphemes(text);
            let preview: String = source
                .by_ref()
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
                let text = if i + 1 == lines && (part.continues || source.next().is_some()) {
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

// On the last available row, budget the basename and diagnostic before
// the directory. The row can start partway through a wrapped path.
fn clip_workspace(text: &str, w: u16) -> String {
    let Some((path, _)) = text.rsplit_once(": ") else {
        return clip_middle(text, w);
    };
    let sep = ['/', '\\'];
    let (Some(first), Some(last)) = (path.find(sep), path.rfind(sep)) else {
        return clip_middle(text, w);
    };
    let tail = &text[last..];
    // On a phone the end of the diagnostic can be just an offset or errno.
    // Keep the filename and the beginning of the reason instead.
    let Some(room) = usize::from(w).checked_sub(width(tail, w) + 1) else {
        return clip(&tail[1..], w);
    };
    let prefix = &text[..first];
    let label = prefix.split_inclusive(": ").next().unwrap_or_default();
    let head = [prefix, label]
        .into_iter()
        .find(|s| width(s, w) <= room)
        .unwrap_or_default();
    clip_middle(&format!("{head}…{tail}"), w)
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

fn paint_filter(frame: &mut Frame, y: u16, menu: &super::commands::Menu) -> bool {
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
        let hint = menu.placeholder();
        let hint = if matches!(menu.screen, MenuScreen::Settings)
            && width(hint, room) > usize::from(room)
        {
            "Type to filter"
        } else {
            hint
        };
        frame.put_str(x, y, &clip(hint, room), DIM);
    } else {
        frame.put_str_width(x, y, &text, Style::default(), room);
    }
    frame.set_cursor(Some((
        (x + width(&text, room) as u16).min(w.saturating_sub(1)),
        y,
    )));
    room > 0 && (text != "…" || query == "…")
}

#[cfg(test)]
mod tests;
