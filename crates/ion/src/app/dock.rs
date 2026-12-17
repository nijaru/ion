mod shortcuts;

use std::ops::Range;

use super::{
    Mode, TuiApp,
    commands::{Choice, MenuKind},
};
use crate::{
    Frame, Picker, Style,
    display::{clip, clip_left, content_width, margin, spans, width},
    list::{SettingValue, SettingsRow, paint_settings},
    view::{
        Row,
        style::{BORDER, BRAND, DIM, WARN},
    },
};

pub(super) struct DockLayout {
    pub live: Range<u16>,
    inline_group: Vec<Row>,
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
        detail_lines: usize,
    },
}

impl DockLayout {
    pub(super) fn inline_rows<'a>(
        &'a self,
        live: &'a crate::view::LiveRows,
    ) -> impl Iterator<Item = &'a Row> {
        self.inline_group
            .iter()
            .chain(live.inline(self.live.len().saturating_sub(self.inline_group.len())))
    }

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
        let w = content_width(w);
        let inline = self.mode == Mode::Inline;
        if self.mode == Mode::Viewer {
            return DockLayout {
                live: self.viewer_header_rows()..h,
                inline_group: Vec::new(),
                footer: h..h,
                footer_rows: Vec::new(),
                dock: None,
            };
        }
        let framed = h >= 4;
        // Keep a publication row whenever the mandatory chrome and input leave room.
        let reserve = u16::from(inline);
        // Don't spend the last active row on extra draft lines, suggestions,
        // queue previews or spacing. Inline output also needs a scrollback row.
        let active = u16::from(self.menu.is_none() && self.live_rows.tool_height() != 0);
        let keep = reserve + active;
        let gap = u16::from(framed && active != 0);
        let mut y = h;
        let footer_rows = match &self.menu {
            _ if h <= 1 => Vec::new(),
            Some(menu) => shortcuts::rows(menu, w, h),
            None => self
                .session
                .lines(w, h, &self.usage, self.status_options, self.queued()),
        };
        let footer = take(&mut y, footer_rows.len() as u16);
        let (top, bottom, body) = if let Some(menu) = &self.menu {
            let room = y.saturating_sub(reserve + 1 + u16::from(framed));
            let filter = menu.filterable() && room >= 1;
            let room = room.saturating_sub(u16::from(filter));
            let describe = (matches!(
                menu.kind,
                MenuKind::Settings | MenuKind::Sessions | MenuKind::Manage
            ) || (matches!(menu.kind, MenuKind::Model | MenuKind::Scoped)
                && !menu.models.facts.is_empty()
                && room >= 4)
                || menu.warning.is_some()
                || (menu.kind == MenuKind::Scoped && self.status.is_some()))
                && room > 0;
            let bottom = (framed && room > u16::from(describe)).then(|| take(&mut y, 1).start);
            let description = describe.then(|| take(&mut y, 1).start);
            let cap = y - u16::from(framed) - u16::from(filter);
            let detail_lines = detail_lines(menu, w.saturating_sub(2).max(1));
            let extra = detail_lines.saturating_sub(1);
            let limit = Picker::<Choice>::MAX_VISIBLE;
            let n = (menu.picker.len() + extra).clamp(1, limit) as u16;
            let available = cap.saturating_sub(reserve).max(1);
            // The list scrolls independently of its filter and help. Keep three
            // choices on short screens before spending rows on separators.
            let gaps = if menu.kind == MenuKind::Settings {
                available.saturating_sub(3).min(3)
            } else {
                0
            };
            if gaps >= 1 {
                y -= 1;
            }
            let list = take(&mut y, n.min(available - gaps));
            if gaps >= 2 {
                y -= 1;
            }
            let filter = filter.then(|| take(&mut y, 1).start);
            if gaps >= 3 {
                y -= 1;
            }
            let top = framed.then(|| take(&mut y, 1).start);
            (
                top,
                bottom,
                Body::Picker {
                    filter,
                    list,
                    description,
                    detail_lines,
                },
            )
        } else {
            let rule = u16::from(framed);
            let body = y - 2 * rule;
            // Keep two lines of editing context on tiny idle terminals before
            // reserving a decorative gap. A running tool takes priority.
            let draft = body.saturating_sub(keep);
            let max = (h.saturating_mul(3) / 10)
                .max(5)
                .min(if draft > 2 { draft - rule } else { draft })
                .max(1);
            let n = self.composer.visible_rows(usize::from(max)) as u16;
            let room = y - n - 2 * rule;
            let cap = if w > 2 {
                room.saturating_sub(keep + gap)
            } else {
                0
            };
            let popup = take(&mut y, (self.complete.len() as u16).min(cap));
            let bottom = framed.then(|| take(&mut y, 1).start);
            let input = take(&mut y, n);
            let top = framed.then(|| take(&mut y, 1).start);
            let available = y.saturating_sub(keep + gap);
            let status = self.status_rows(available.min(6), framed);
            // Queue previews belong to the transcript, not the input frame.
            // Never displace a preview or the inline publication row for a gap.
            if framed
                && self.queued() > 0
                && !status.is_empty()
                && status.len() < usize::from(y.saturating_sub(keep))
            {
                y -= 1;
            }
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
        if framed && y > keep {
            y -= 1;
        }
        let (live, inline_group) = if inline {
            let room = y.saturating_sub(reserve);
            let (height, group) = self.inline_window(usize::from(room));
            (y - height as u16..y, group)
        } else {
            (0..y, Vec::new())
        };
        DockLayout {
            live,
            inline_group,
            footer,
            footer_rows,
            dock: Some(BottomDock { top, bottom, body }),
        }
    }

    fn inline_window(&self, cap: usize) -> (usize, Vec<Row>) {
        let room = cap.saturating_sub(self.live_rows.tool_height());
        let group = if room == 0 {
            Vec::new()
        } else {
            self.open_group_rows(room)
        };
        // Limit speculative reasoning, not completed calls or running tools.
        let live = if self.transcript.live().text.is_empty() && self.live_rows.tool_height() == 0 {
            self.live_rows.len().min(6)
        } else {
            self.live_rows.len()
        };
        (cap.min(group.len() + live), group)
    }

    pub(super) fn paint_dock(&mut self, frame: &mut Frame, layout: &DockLayout) {
        let Some(dock) = &layout.dock else { return };
        let w = frame.size().0;
        let pad = margin(w);
        match &dock.body {
            Body::Composer {
                input,
                popup,
                status_top,
                status,
            } => {
                for (y, row) in (*status_top..).zip(status) {
                    frame.put_spans(pad, y, &row.spans, content_width(w));
                }
                self.paint_input(frame, input);
                if let Some(y) = dock.top {
                    paint_rule(frame, y, self.activity_row(w));
                }
                if let Some(y) = dock.bottom {
                    paint_rule(frame, y, None);
                }
                self.complete.paint(frame, popup.clone());
            }
            Body::Picker {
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
                    paint_rule(frame, y, Some(Row::plain(clip(&menu.heading(w), w), DIM)));
                }
                if let Some(y) = filter {
                    paint_filter(frame, *y, menu);
                }
                let empty = menu.empty_text();
                if menu.kind == MenuKind::Settings {
                    let selected = menu.picker.selected().map(|row| row.id.clone());
                    let rows: Vec<_> = menu
                        .picker
                        .reveal(list.len())
                        .iter()
                        .filter_map(|row| {
                            let value = match row.id {
                                Choice::Setting(super::commands::Setting::FileSearch)
                                    if self.file_search.is_none() =>
                                {
                                    SettingValue::Custom {
                                        locked: !row.available,
                                    }
                                }
                                Choice::Setting(setting) => SettingValue::Toggle {
                                    on: setting.enabled(prefs),
                                    locked: !row.available,
                                },
                                _ => return None,
                            };
                            Some(SettingsRow {
                                label: &row.label,
                                value,
                                selected: selected.as_ref() == Some(&row.id),
                            })
                        })
                        .collect();
                    // Scrolling a locked row out of view must not shift every value.
                    let columns = menu.all_rows.iter().fold((0, false), |(n, locked), row| {
                        (n.max(width(&row.label, w) as u16), locked || !row.available)
                    });
                    paint_settings(frame, list.clone(), 0, &rows, columns, Some(empty));
                } else if menu.kind == MenuKind::Providers {
                    menu.paint_providers(frame, list.clone());
                } else if matches!(menu.kind, MenuKind::Model | MenuKind::Scoped) {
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
                if let Some(y) = description {
                    let context = menu.picker.selected().and_then(|r| match &r.id {
                        Choice::Model(id) => menu.models.detail(id),
                        _ => None,
                    });
                    let (text, style) = if let Some(warning) = &menu.warning {
                        (warning.as_str(), WARN)
                    } else if let Some(status) = &self.status {
                        let style = if menu.kind == MenuKind::Model {
                            DIM
                        } else {
                            WARN
                        };
                        (status.as_str(), style)
                    } else {
                        let detail = lock.or(context.as_deref()).or_else(|| menu.description());
                        (detail.unwrap_or_default(), DIM)
                    };
                    let room = content_width(w).saturating_sub(2);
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
                    let x = if menu.kind == MenuKind::Settings {
                        2
                    } else {
                        pad + 2
                    };
                    frame.put_str(x, *y, &text, style);
                }
                if let Some(y) = dock.bottom {
                    paint_rule(frame, y, None);
                }
            }
        }
        for (y, row) in layout.footer.clone().zip(&layout.footer_rows) {
            frame.put_spans(pad, y, &row.spans, content_width(w));
        }
    }

    fn paint_input(&mut self, frame: &mut Frame, input: &Range<u16>) {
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
            frame.put_str(margin - 2, input.start, "›", style);
        }
        let rows = self.composer.layout();
        let start = self
            .draft_window
            .reveal(rows.row, rows.ranges.len(), n)
            .start;
        if margin > 2 {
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

    fn status_rows(&self, cap: u16, framed: bool) -> Vec<Row> {
        if cap == 0 {
            return Vec::new();
        }
        let w = content_width(self.size.0);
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
            let hint = if self.operator {
                "Command interrupted · /recover records an unknown outcome without rerunning it"
            } else {
                "Interrupted turn paused; type /recover to recover"
            };
            let mut row = Row::plain(hint, DIM);
            if queued != 0 {
                row.push(&format!(" · {queued} queued"), DIM);
            }
            rows.push(row);
        } else if self.stopping() {
            rows.push(Row::plain("Stopping", DIM));
        } else if self.compacting {
            use super::turns::ManualCompact;
            let label = match self.manual_compact {
                ManualCompact::Cancelling => None, // Already shown in the status line.
                ManualCompact::Idle => Some("Compacting context · Esc stops turn"),
                _ => Some("Compacting context · Esc cancels"),
            };
            if let Some(label) = label {
                rows.push(Row::plain(label, DIM).clipped(w));
            }
        } else if !framed && let Some(row) = self.activity_row(w) {
            rows.push(row);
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
        // Give a single pending message two lines. With multiple messages
        // prioritize seeing each one over wrapping the first.
        let lines = if queued == 1 { slots.min(2) } else { 1 };
        for (mode, text) in self.previews().take(n) {
            let label = format!("{mode}: ");
            let cols = w.saturating_sub(label.len() as u16);
            let preview: String = text
                .chars()
                .take(usize::from(w) * lines + 1)
                .filter(|&c| c != '\r')
                .map(|c| {
                    if c.is_control() && !(c == '\n' && lines > 1) {
                        ' '
                    } else {
                        c
                    }
                })
                .collect();
            for (i, part) in spans(&preview, cols).take(lines).enumerate() {
                let mut row = Row::plain(
                    if i == 0 {
                        label.clone()
                    } else {
                        " ".repeat(label.len())
                    },
                    DIM,
                );
                if i + 1 == lines && part.end < preview.len() {
                    row.push(
                        &clip(&format!("{}…", &preview[part]), cols),
                        Style::default(),
                    );
                } else {
                    row.push(&preview[part], Style::default());
                }
                rows.push(row);
            }
        }
        if queued > n && n < slots {
            rows.push(Row::plain(format!("+{} more", queued - n), DIM));
        }
        rows
    }
}

pub(super) fn input_margin(w: u16) -> u16 {
    if w >= 4 { 2 + margin(w) } else { 0 }
}

fn take(y: &mut u16, n: u16) -> Range<u16> {
    let end = *y;
    *y -= n;
    *y..end
}

fn paint_rule(frame: &mut Frame, y: u16, row: Option<Row>) {
    let w = frame.size().0;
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
}

fn detail_lines(menu: &super::commands::Menu, w: u16) -> usize {
    if matches!(menu.kind, MenuKind::Help | MenuKind::SessionInfo)
        && let Some(row) = menu.picker.selected()
    {
        return crate::view::flow(&row.label, w).take(4).count();
    }
    1
}

fn paint_details(
    frame: &mut Frame,
    menu: &mut super::commands::Menu,
    area: Range<u16>,
    lines: usize,
) {
    let w = frame.size().0;
    let pad = margin(w);
    let room = content_width(w).saturating_sub(2).max(1);
    let lines = lines.min(area.len());
    let selected = menu.picker.selected().map(|row| row.id.clone());
    let mut y = area.start;
    for row in menu.picker.reveal(area.len() + 1 - lines) {
        if Some(&row.id) == selected.as_ref() {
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
    let query = &menu.query;
    let w = frame.size().0;
    let x = if menu.kind == MenuKind::Settings {
        2
    } else {
        margin(w)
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
