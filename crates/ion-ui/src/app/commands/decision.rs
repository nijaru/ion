use std::{ops::Range, sync::Arc};

use ion_agent::{Decision, DecisionInbox, HumanRequest, RequestKind};
use uuid::Uuid;

use super::{Choice, Key, MenuScreen, PickerRow, TuiApp, prompts::preview};
use crate::{
    Frame, Style,
    app::keys::*,
    display::{content_width, margin},
    view::style::DIM,
};

#[cfg(test)]
mod tests;

// Display one request at a time, in registration order. Arrival can only
// change the hint beside the draft; focus changes require an explicit key.
pub(in crate::app) struct Prompt {
    host: DecisionInbox,
    request: Arc<HumanRequest>,
    draft: String,
    warning: Option<String>,
}

impl Prompt {
    pub(in crate::app) fn kind(&self) -> &RequestKind {
        &self.request.kind
    }

    pub(in crate::app) fn id(&self) -> Uuid {
        self.request.id
    }

    pub(in crate::app) fn preview(&self) -> String {
        let key = label(RESPOND);
        match &self.request.kind {
            RequestKind::Question { text, .. } => {
                let action = if self.draft.is_empty() {
                    "reply"
                } else {
                    "resume reply"
                };
                preview(format!("{key} {action} · "), &prose(text), 0)
            }
            RequestKind::Approval { call, .. } => {
                let tool = prose(&call.tool);
                match call.args.get("command").and_then(|value| value.as_str()) {
                    Some(command) => preview(
                        format!("{key} review · {tool} "),
                        &format!("{command:?}"),
                        0,
                    ),
                    None => format!("{key} review · {tool}"),
                }
            }
        }
    }
}

fn row(id: Choice, label: impl Into<String>) -> PickerRow<Choice> {
    PickerRow {
        id,
        label: label.into(),
        available: true,
    }
}

pub(in crate::app) struct RequestScreen {
    pub id: Uuid,
    pub view: RequestView,
}

impl MenuScreen {
    pub(in crate::app) fn request(&self) -> Option<&RequestScreen> {
        match self {
            Self::Question(request) | Self::Review(request) => Some(request),
            _ => None,
        }
    }

    pub(in crate::app) fn request_mut(&mut self) -> Option<&mut RequestScreen> {
        match self {
            Self::Question(request) | Self::Review(request) => Some(request),
            _ => None,
        }
    }
}

impl super::Menu {
    fn reset_review(&mut self, size: (u16, u16)) {
        if matches!(self.screen, MenuScreen::Review(_)) {
            self.picker.clear_selection();
            self.warning =
                (size.0 < 24 || size.1 < 6).then(|| "Enlarge to review (min 24×6)".into());
        }
    }
}

// Preserve readable prose, but never let embedded controls reorder the UI.
pub(in crate::app) fn prose(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\n' | '\'' | '"' | '\\' => out.push(c),
            _ => out.extend(c.escape_debug()),
        }
    }
    out
}

#[derive(Default)]
pub(in crate::app) struct RequestView {
    // Byte offsets in the escaped source, excluding soft-wrap markers.
    lines: Vec<(usize, String)>,
    anchor: usize,
    top: usize,
    page: usize,
}

impl RequestView {
    pub(super) fn excerpt(text: &str, width: u16) -> Self {
        let text = prose(text);
        let width = content_width(width).saturating_sub(2).max(1);
        let lines = crate::view::flow(&text, width)
            .map(|r| (r.start, text[r].to_owned()))
            .collect();
        Self {
            lines,
            ..Self::default()
        }
    }

    pub(super) fn page(&mut self, down: bool) {
        let page = self.page.max(1) as isize;
        self.scroll(if down { page } else { -page });
    }

    fn new(request: &HumanRequest, width: u16) -> Self {
        let mut view = Self::default();
        let w = content_width(width).saturating_sub(2).max(1);
        // Quote strings BEFORE escaping non-ASCII, so literal backslashes and
        // controls cannot masquerade as one another. Mark soft wraps explicitly;
        // word wrapping would discard significant spaces in commands and paths.
        let mut offset = 0;
        let mut field = |line: String| {
            let mut ascii = String::new();
            for c in line.chars() {
                if c.is_ascii_graphic() || c == ' ' {
                    ascii.push(c);
                } else {
                    ascii.extend(c.escape_unicode());
                }
            }
            let mut rest = ascii.as_str();
            while rest.len() > usize::from(w) {
                let (part, tail) = rest.split_at(usize::from(w.saturating_sub(1).max(1)));
                view.lines.push((offset, format!("{part}↪")));
                offset += part.len();
                rest = tail;
            }
            view.lines.push((offset, rest.to_owned()));
            offset += rest.len() + 1;
        };
        match &request.kind {
            RequestKind::Question { text, .. } => {
                field(format!("Workspace: {:?}", request.cwd));
                let text = prose(text);
                view.lines.extend(
                    crate::view::flow(&text, w).map(|r| (offset + r.start, text[r].into())),
                );
            }
            RequestKind::Approval { call, reason } => {
                field(format!("Tool: {:?}  Reason: {reason:?}", call.tool));
                field(format!("Workspace: {:?}", request.cwd));
                if let Some(args) = call.args.as_object() {
                    if let Some(command) = args.get("command").and_then(|v| v.as_str()) {
                        field(format!("Command: {command:?}"));
                    }
                    for (key, value) in args {
                        if key != "command" || !value.is_string() {
                            field(format!("Arg {key:?}: {value}"));
                        }
                    }
                } else {
                    field(format!("Args: {}", call.args));
                }
            }
        }
        view
    }

    pub(in crate::app) fn len(&self) -> usize {
        self.lines.len()
    }

    fn at_end(&self) -> bool {
        self.page > 0 && self.top + self.page >= self.len()
    }

    fn reflow(&mut self, mut next: Self) {
        // Preserve the requested byte even if a taller page needs padding
        // above it. Repeated resizes must not drift toward the beginning.
        next.anchor = self.anchor;
        next.top = next
            .lines
            .partition_point(|(at, _)| *at <= self.anchor)
            .saturating_sub(1);
        *self = next;
    }

    pub(in crate::app) fn scroll(&mut self, delta: isize) {
        self.top = self
            .top
            .saturating_add_signed(delta)
            .min(self.len().saturating_sub(self.page.max(1)));
        self.anchor = self.lines.get(self.top).map_or(0, |line| line.0);
    }

    pub(in crate::app) fn paint(&mut self, frame: &mut Frame, area: Range<u16>) {
        self.page = area.len();
        self.top = self.top.min(self.len().saturating_sub(self.page));
        let x = margin(frame.size().0);
        for (y, (_, line)) in area.clone().zip(&self.lines[self.top..]) {
            frame.put_str(x + 2, y, line, Style::default());
        }
        if !area.is_empty() {
            if self.top > 0 {
                frame.put_str(x, area.start, "↑", DIM);
            }
            if !self.at_end() {
                frame.put_str(x, area.end - 1, "↓", DIM);
            }
        }
    }
}

impl TuiApp {
    pub(in crate::app) fn refresh_decision(&mut self, host: Option<&DecisionInbox>) {
        self.set_prompt(host.and_then(|host| {
            Some(Prompt {
                host: host.clone(),
                request: host.pending().into_iter().next()?,
                draft: String::new(),
                warning: None,
            })
        }));
    }

    fn set_prompt(&mut self, next: Option<Prompt>) {
        if self.session.decision.as_ref().map(Prompt::id) == next.as_ref().map(Prompt::id) {
            return;
        }
        self.session.decision = next;
        if let Some(menu) = &mut self.session.menu
            && menu.screen.request().is_some()
        {
            // Keep the cancelled editor in place. Never route a buffered
            // reply into a different request or the underlying composer.
            menu.warning = Some("Request closed · Esc to return".into());
            menu.picker.clear_selection();
        }
        self.session.scheduler.immediate();
    }

    pub(in crate::app) fn show_request(&mut self) {
        let Some(prompt) = &mut self.session.decision else {
            return;
        };
        let request = RequestScreen {
            id: prompt.id(),
            view: RequestView::new(&prompt.request, self.ui.size.0),
        };
        let draft = std::mem::take(&mut prompt.draft);
        let warning = prompt.warning.take();
        let (screen, rows) = match prompt.request.kind {
            RequestKind::Question { .. } => (
                MenuScreen::Question(request),
                vec![
                    row(Choice::Reply, "Send reply"),
                    row(Choice::Decline, "Decline"),
                ],
            ),
            RequestKind::Approval { .. } => (
                MenuScreen::Review(request),
                vec![row(Choice::Deny, "Deny"), row(Choice::Allow, "Allow once")],
            ),
        };
        self.open_menu(screen, rows, None);
        if let Some(menu) = &mut self.session.menu {
            menu.query = draft;
            menu.warning = warning;
            menu.reset_review(self.ui.size);
        }
    }

    pub(in crate::app) fn reflow_request(&mut self) {
        if let Some(menu) = &mut self.session.menu
            && let MenuScreen::Handoff(h) = &mut menu.screen
            && let Some(view) = &mut h.view
        {
            view.reflow(RequestView::excerpt(&h.excerpt, self.ui.size.0));
        }
        if let Some(menu) = &mut self.session.menu
            && let Some(request) = menu.screen.request_mut()
            && let Some(prompt) = self
                .session
                .decision
                .as_ref()
                .filter(|p| p.id() == request.id)
        {
            request
                .view
                .reflow(RequestView::new(&prompt.request, self.ui.size.0));
            menu.reset_review(self.ui.size);
        }
    }

    // Unlike other pickers, do not stage a selection while a bundled Enter
    // could still be waiting in the event queue or on the terminal itself.
    pub(in crate::app) fn pending_review(&mut self) -> Option<&mut super::Menu> {
        self.session.menu.as_mut().filter(|m| {
            matches!(m.screen, MenuScreen::Review(_))
                && m.picker.selected().is_some()
                && m.picker.painted_selection().is_none()
        })
    }

    pub(super) fn request_input(&mut self, key: Key) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let review = matches!(menu.screen, MenuScreen::Review(_));
        let Some(request) = menu.screen.request_mut() else {
            return;
        };
        let prompt = self
            .session
            .decision
            .as_mut()
            .filter(|p| p.id() == request.id);
        if matches!(key, BACK | CANCEL) {
            if let Some(prompt) = prompt {
                prompt.draft = std::mem::take(&mut menu.query);
                prompt.warning = menu.warning.take();
            }
            self.session.menu = None;
            return;
        }
        if prompt.is_none() {
            return;
        }
        let view = &mut request.view;
        let page = view.page as isize;
        if review && !(matches!(key, Key::Up | Key::Down) && view.at_end()) {
            menu.picker.clear_selection();
        }
        match key {
            Key::PageUp => view.scroll(-page),
            Key::PageDown => view.scroll(page),
            Key::Home => view.scroll(-isize::MAX),
            Key::End => view.scroll(isize::MAX),
            // Never arm Allow while part of the command is below the fold.
            Key::Down if review && !view.at_end() => view.scroll(page),
            Key::Up | Key::Down => {
                menu.picker.scroll_by(if key == Key::Up { -1 } else { 1 });
            }
            _ => menu.input(key),
        }
    }

    pub(super) fn respond(&mut self, choice: Choice) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let Some(request) = menu.screen.request() else {
            return;
        };
        let Some(prompt) = self
            .session
            .decision
            .as_ref()
            .filter(|p| p.id() == request.id)
        else {
            return;
        };
        let decision = match choice {
            Choice::Reply if menu.warning.is_none() && !menu.query.trim().is_empty() => {
                Decision::Answer(menu.query.clone())
            }
            Choice::Decline => Decision::Decline,
            Choice::Deny => Decision::Deny,
            Choice::Allow
                if self.ui.size.0 >= 24 && self.ui.size.1 >= 6 && request.view.at_end() =>
            {
                Decision::AllowOnce
            }
            _ => return,
        };
        match prompt.host.respond(request.id, decision) {
            Ok(()) => {
                let host = prompt.host.clone();
                self.session.menu = None;
                self.refresh_decision(Some(&host));
            }
            Err(err) => menu.warning = Some(err.into()),
        }
    }
}
