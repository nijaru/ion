use super::{
    Body, BottomDock, DockLayout, Frame, LiveWindow, MenuScreen, Range, Row, TuiApp, shortcuts,
};
use crate::{
    app::{commands::Menu, footer::PHONE},
    display::{clip, content_width},
    view::{flow, style::BOLD},
};

impl DockLayout {
    // Fit the output tail in place. Only request a smaller projection if
    // the chrome, caret and fixed portion of the preview don't fit.
    pub(super) fn fit_reflow(&mut self, frame: &Frame, width: u16, height: u16) -> Option<usize> {
        let h = frame.size().1;
        let mut room =
            usize::from(height).saturating_sub(frame.reflow_rows(self.live.end..h, width));
        let output = self.preview.batch_output();
        let fixed = self.preview.height - output.as_ref().map_or(0, Range::len);
        let mut fit = 0;
        for i in (0..self.preview.height).rev() {
            if output.as_ref().is_some_and(|rows| rows.contains(&i)) {
                continue;
            }
            let y = self.live.start + i as u16;
            let cost = frame.reflow_rows(y..y + 1, width);
            if cost > room {
                return Some(fit);
            }
            room -= cost;
            fit += 1;
        }
        let output = output?;
        if room == 0 && self.live.len() > fixed {
            return Some(fixed);
        }
        let start = self.live.start + output.start as u16;
        // Each tail slot needs one row even when blank. Spend only the
        // remaining reflow budget on wrapping, newest output first.
        let slots = room.min(self.live.len() - fixed);
        self.live.start = self.live.end - (fixed + slots) as u16;
        room -= slots;
        let mut shown = 0;
        for y in (start..start + output.len() as u16).rev().take(slots) {
            let extra = frame.reflow_rows(y..y + 1, width) - 1;
            if extra > room {
                break;
            }
            room -= extra;
            shown += 1;
        }
        self.preview.trim_output(shown);
        None
    }
}

impl TuiApp {
    pub(super) fn plan_dock(&self, rows: usize, compact: bool) -> DockLayout {
        let h = self.ui.size.1;
        let (dock, footer_rows, image) = self.measure_dock(rows, compact);
        let footer = h - footer_rows.len() as u16..h;
        let mut y = dock.remaining;
        let keep = dock.keep;
        let framed = dock.top.is_some();
        let status = match &dock.body {
            Body::Composer { status_cap, .. } => self.status_rows(*status_cap, framed),
            Body::Picker { .. } => Vec::new(),
        };
        // Queue previews belong to the transcript, not the input frame.
        // Never displace a preview or the inline publication row for a gap.
        if framed
            && (self.queued() > 0 || self.session.transcript.queued_steers().len() > 0)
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
        DockLayout {
            live: 0..y,
            preview: LiveWindow::default(),
            image,
            footer,
            footer_rows,
            dock: Some(dock),
            status,
            status_top,
        }
    }

    fn measure_dock(&self, rows: usize, compact: bool) -> (BottomDock, Vec<Row>, Option<u16>) {
        let (w, h) = self.ui.size;
        let draft_width = self.ui.draft_width();
        let w = content_width(w);
        // The same feedback needs a row on a short desktop pane as on a phone.
        let notices = u16::from(self.session.warning.is_some())
            + u16::from(self.session.workspace_notice.is_some())
            + u16::from(self.session.stalled_paste)
            + u16::from(self.session.transcript.queued_steers().len() > 0)
            + u16::from(self.ui.status.is_some())
            + u16::from(self.phase() == crate::app::turns::Phase::Paused)
            + self
                .session
                .armed
                .map_or(0, |armed| flow(armed.prompt(), w).count() as u16);
        let reserve = u16::from(self.inline());
        let image = h > 1 && self.session.menu.is_none() && self.session.attachment.is_some();
        let decision = self
            .session
            .decision
            .as_ref()
            .filter(|_| self.session.menu.is_none() && h > 2 + u16::from(image));
        // Allocate decisions and attachment review before budgeting the footer.
        // Never truncate a two-row footer after it has split model and badges.
        let available = h.saturating_sub(u16::from(image) + u16::from(decision.is_some()));
        let activity = self.phase().working();
        // Inline history already has a publication row. In fullscreen the
        // viewport itself must retain the last result when live output ends.
        let tail = if self.inline() {
            self.session.live_rows.tool_height() != 0
        } else {
            !self.session.transcript.items().is_empty() || self.session.live_rows.len() != 0
        };
        let room =
            available.saturating_sub(reserve + u16::from(tail) + notices + u16::from(activity) + 1);
        let mut footer_rows = match &self.session.menu {
            _ if h <= 1 => Vec::new(),
            Some(menu) => shortcuts::rows(menu, w, h, self.session.snapshot.meta),
            None if room == 0 => Vec::new(),
            None => self.session.snapshot.lines(
                content_width(draft_width),
                available,
                &self.session.usage,
                self.ui.status_options,
                self.queued(),
            ),
        };
        if self.session.menu.is_none() && footer_rows.len() > usize::from(room) {
            footer_rows.clear();
        }
        if let Some(prompt) = decision {
            footer_rows.insert(0, Row::plain(clip(&prompt.preview(), w), BOLD));
        }
        let rows = rows.min(usize::from((h * 3 / 10).max(5)));
        // tmux can reflow erased trailing cells (e.g. a former rule)
        // before SIGWINCH. Painted text widths alone undercount the rows
        // that can push unsent input into history. Drop rules first, then
        // scroll the draft window around the caret, never the draft itself.
        let (rows, compact) = match self.ui.reflow_width {
            Some(cols) if self.inline() && self.ui.size.0 > cols => {
                let slots = usize::from(h / draft_width.div_ceil(cols));
                let room = slots.saturating_sub(footer_rows.len() + usize::from(image));
                (rows.min(room.max(1)), compact || rows + 2 > room)
            }
            _ => (rows, compact),
        };
        let image = image.then(|| h - footer_rows.len() as u16 - 1);
        let space = Space {
            width: w,
            height: h,
            end: image.unwrap_or(h - footer_rows.len() as u16),
            reserve,
        };
        let dock = match &self.session.menu {
            Some(menu) => space.picker(menu, self.ui.status.is_some()),
            None => space.draft(
                rows,
                self.session.complete.len(),
                tail,
                activity,
                notices,
                compact,
            ),
        };
        (dock, footer_rows, image)
    }
}

// Room left for the dock after the footer, decision and attachment.
struct Space {
    width: u16,
    height: u16,
    end: u16,
    reserve: u16,
}

impl Space {
    fn picker(self, menu: &Menu, has_status: bool) -> BottomDock {
        let Self {
            width: w,
            height: h,
            end: mut y,
            reserve,
        } = self;
        // Never spend the last warning or selected-choice row on chrome.
        let detail = u16::from(menu.requires_detail() || menu.warning.is_some() || has_status);
        let context_lines = match &menu.screen {
            MenuScreen::Handoff(h) => h.view.as_ref().map_or(0, |v| v.len()),
            _ => menu.screen.request().map_or(0, |r| r.view.len()),
        };
        let request = u16::from(context_lines > 0);
        let input =
            u16::from(!menu.query.is_empty() || matches!(menu.screen, MenuScreen::ControlInput));
        let framed = h >= 4 && y > reserve + 1 + detail + request + input;
        let room = y.saturating_sub(reserve + 1 + u16::from(framed));
        let filter = menu.filterable() && room > detail + request;
        let room = room.saturating_sub(u16::from(filter));
        let detail_room = w.saturating_sub(2);
        let elided = menu.elided_model(detail_room);
        let describe = (elided.is_some()
            || matches!(menu.screen, MenuScreen::Settings | MenuScreen::Sessions(_))
            || (room >= 4
                && menu.screen.model_list().is_some_and(|models| {
                    !models.facts.is_empty() || (w < 36 && menu.screen.default_model().is_some())
                }))
            || menu.description(detail_room).is_some()
            || detail != 0)
            && room > 0;
        let description_rows: u16 = if !describe {
            0
        } else if matches!(menu.screen, MenuScreen::Settings) {
            menu.settings_help_rows(detail_room, room)
        } else if let Some(id) = elided {
            // A refresh warning must not replace the only distinguishing
            // portion of an elided model ID when both fit.
            let notice = u16::from(menu.warning.is_some() || has_status);
            let max = room.saturating_sub(2).max(1) - notice;
            notice
                + crate::display::spans(id, detail_room)
                    .take(usize::from(max))
                    .count() as u16
        } else if matches!(
            menu.screen,
            MenuScreen::SearchProviders(_) | MenuScreen::Changes
        ) && menu.warning.is_none()
            && !has_status
            && let Some(text) = menu.description(detail_room)
        {
            flow(text, detail_room).take(usize::from(room)).count() as u16
        } else {
            1
        };
        let bottom = (framed && room > description_rows + request).then(|| take(&mut y, 1).start);
        let description = take(&mut y, description_rows);
        let cap = y - u16::from(framed) - u16::from(filter);
        let detail_lines = detail_lines(menu, detail_room.max(1));
        let available = cap.saturating_sub(reserve).max(1);
        // Anchor the filter to the unfiltered catalog, not today's match count.
        // Only reference views need extra lines for the selected description.
        let catalog = match &menu.screen {
            MenuScreen::Models(browser) => browser.browse_len,
            _ => menu.all_rows.len(),
        };
        let choices = catalog.max(menu.picker.len()).max(1);
        let rows = match menu.screen {
            MenuScreen::Help | MenuScreen::SessionInfo => choices + MAX_DETAIL - 1,
            _ => choices.min(12),
        };
        let reserve_context = u16::from(context_lines > 0 && available > 1);
        let rows = rows.min(usize::from(available - reserve_context)) as u16;
        // Separators are optional. Never trade a choice for whitespace.
        let gaps = if matches!(menu.screen, MenuScreen::Settings) {
            available - rows
        } else {
            0
        };
        y -= u16::from(gaps >= 1);
        let list = take(&mut y, rows);
        y -= u16::from(gaps >= 2);
        let filter = filter.then(|| take(&mut y, 1).start);
        y -= u16::from(gaps >= 3);
        let context = take(
            &mut y,
            context_lines.min(usize::from(available - rows)) as u16,
        );
        let top = framed.then(|| take(&mut y, 1).start);

        BottomDock {
            top,
            bottom,
            body: Body::Picker {
                context,
                filter,
                list,
                description,
                detail_lines,
            },
            remaining: y,
            keep: reserve,
        }
    }

    fn draft(
        self,
        rows: usize,
        suggestions: usize,
        tail: bool,
        activity: bool,
        notices: u16,
        compact: bool,
    ) -> BottomDock {
        let Self {
            width: w,
            height: h,
            end: mut y,
            reserve,
        } = self;
        // Protect the caret, warnings and selected completion before rules,
        // extra draft context, more suggestions or queue previews.
        let selected = u16::from(w <= PHONE && suggestions != 0 && w > 2);
        let required = reserve + notices + selected + 1;
        // An otherwise empty inline dock can occupy the publication row.
        let framed_rows = if notices + selected == 0 && !tail {
            3
        } else {
            required + u16::from(tail) + 2
        };
        let framed = !compact && h >= 4 && y >= framed_rows;
        let rule = u16::from(framed);
        let body = y - 2 * rule;
        // The activity label shares the top rule when the dock is framed.
        let activity = u16::from(activity && !framed);
        let notices = notices + activity;
        let keep = reserve + u16::from(tail && body > required + activity);
        let draft = body.saturating_sub(keep + notices + selected);
        let max = if draft > 2 {
            draft - rule
        } else {
            draft.max(1)
        };
        let n = rows.min(usize::from(max)) as u16;
        let room = body - n;
        // Removing the rules and gap buys reflow room, not more completions.
        let gap = u16::from((framed || compact) && tail && room > keep + notices + selected);
        let cap = if w > 2 {
            room.saturating_sub(keep + gap + notices + 2 * u16::from(compact))
        } else {
            0
        };
        let popup = take(&mut y, (suggestions as u16).min(cap));
        let bottom = framed.then(|| take(&mut y, 1).start);
        let input = take(&mut y, n);
        let top = framed.then(|| take(&mut y, 1).start);

        BottomDock {
            top,
            bottom,
            body: Body::Composer {
                input,
                popup,
                status_cap: y.saturating_sub(keep + gap).min(6),
            },
            remaining: y,
            keep,
        }
    }
}

fn take(y: &mut u16, n: u16) -> Range<u16> {
    let end = *y;
    *y -= n;
    *y..end
}

const MAX_DETAIL: usize = 4;

fn detail_lines(menu: &Menu, w: u16) -> usize {
    if matches!(menu.screen, MenuScreen::Help | MenuScreen::SessionInfo)
        && let Some(row) = menu.picker.selected()
    {
        return crate::view::flow(&row.label, w).take(MAX_DETAIL).count();
    }
    1
}
