use std::{collections::HashMap, ops::Range, sync::Arc};

use ion_agent::{Decision, DecisionInbox, HumanRequest, RequestKind};
use uuid::Uuid;

use super::{Choice, Key, MenuKind, PickerRow, TuiApp, prompts::preview};
use crate::{
    Frame, Style,
    app::keys::*,
    display::{content_width, margin},
    view::style::DIM,
};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(in crate::app) struct Inbox {
    host: Option<DecisionInbox>,
    pending: Vec<Arc<HumanRequest>>,
    drafts: HashMap<Uuid, String>,
}

impl Inbox {
    pub(in crate::app) fn blocking(&self) -> Option<&RequestKind> {
        self.pending
            .iter()
            .map(|r| &r.kind)
            .find(|kind| !matches!(kind, RequestKind::Note { .. }))
    }

    pub(in crate::app) fn find(&self, id: Uuid) -> Option<&HumanRequest> {
        self.pending.iter().find(|r| r.id == id).map(AsRef::as_ref)
    }

    pub(in crate::app) fn badge(&self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let notes = self
            .pending
            .iter()
            .filter(|r| matches!(r.kind, RequestKind::Note { .. }))
            .count();
        let counts = match (self.pending.len() - notes, notes) {
            (0, n) => format!("{n} FYI"),
            (n, 0) => format!("{n} waiting"),
            (n, m) => format!("{n} waiting · {m} FYI"),
        };
        Some(format!("Alt+R · {counts}"))
    }

    fn rows(&self) -> Vec<PickerRow<Choice>> {
        let multiple = self
            .pending
            .windows(2)
            .any(|pair| pair[0].session != pair[1].session);
        self.pending
            .iter()
            .map(|r| {
                let (kind, text) = match &r.kind {
                    RequestKind::Approval { call, .. } => ("Review", call.tool.as_str()),
                    RequestKind::Note { text, .. } => ("FYI", text.as_str()),
                    RequestKind::Question { text, .. } => ("Question", text.as_str()),
                };
                let draft = if self.drafts.contains_key(&r.id) {
                    " · draft"
                } else {
                    ""
                };
                let mut label = preview(format!("{kind}{draft} · "), &prose(text), 0);
                if multiple {
                    label.push_str(&format!(" · {}", r.session.short()));
                }
                row(Choice::Request(r.id), label)
            })
            .collect()
    }
}

fn row(id: Choice, label: impl Into<String>) -> PickerRow<Choice> {
    PickerRow {
        id,
        label: label.into(),
        available: true,
    }
}

impl MenuKind {
    pub(in crate::app) fn request(self) -> Option<Uuid> {
        match self {
            Self::Question(id) | Self::Review(id) | Self::Note(id) => Some(id),
            _ => None,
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
    lines: Vec<String>,
    top: usize,
    page: usize,
}

impl RequestView {
    fn new(request: &HumanRequest, width: u16) -> Self {
        let mut view = Self::default();
        let w = content_width(width).saturating_sub(2).max(1);
        // Quote strings BEFORE escaping non-ASCII, so literal backslashes and
        // controls cannot masquerade as one another. Mark soft wraps explicitly;
        // word wrapping would discard significant spaces in commands and paths.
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
                view.lines.push(format!("{part}↪"));
                rest = tail;
            }
            view.lines.push(rest.to_owned());
        };
        match &request.kind {
            RequestKind::Question { text, .. } | RequestKind::Note { text, .. } => {
                field(format!("Workspace: {:?}", request.cwd));
                let text = prose(text);
                view.lines
                    .extend(crate::view::flow(&text, w).map(|r| text[r].into()));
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

    pub(in crate::app) fn scroll(&mut self, delta: isize) {
        self.top = self
            .top
            .saturating_add_signed(delta)
            .min(self.len().saturating_sub(self.page));
    }

    pub(in crate::app) fn paint(&mut self, frame: &mut Frame, area: Range<u16>) {
        self.page = area.len();
        self.scroll(0);
        let x = margin(frame.size().0);
        for (y, line) in area.clone().zip(&self.lines[self.top..]) {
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
    pub(in crate::app) fn refresh_inbox(&mut self, host: Option<&DecisionInbox>) {
        self.inbox.host = host.cloned();
        self.inbox.pending = host.map(DecisionInbox::pending).unwrap_or_default();
        self.inbox
            .drafts
            .retain(|id, _| self.inbox.pending.iter().any(|r| r.id == *id));
        if let Some(menu) = &mut self.menu {
            if menu.kind == MenuKind::Inbox {
                menu.all_rows = self.inbox.rows();
                menu.picker.replace(menu.all_rows.clone());
            } else if let Some(id) = menu.kind.request()
                && self.inbox.find(id).is_none()
            {
                // Keep the cancelled editor in place. Never route a buffered
                // reply into a different request or the underlying composer.
                menu.warning = Some("Request closed · Esc to return".into());
                menu.picker.clear_selection();
            }
        }
        self.scheduler.immediate();
    }

    pub(in crate::app) fn show_inbox(&mut self) {
        self.open_menu(MenuKind::Inbox, self.inbox.rows(), None);
    }

    pub(super) fn show_request(&mut self, id: Uuid) {
        let Some(request) = self.inbox.find(id) else {
            return;
        };
        let (kind, rows) = match request.kind {
            RequestKind::Question { .. } => (
                MenuKind::Question(id),
                vec![
                    row(Choice::Reply, "Send reply"),
                    row(Choice::Decline, "Decline"),
                ],
            ),
            RequestKind::Note { .. } => (MenuKind::Note(id), vec![row(Choice::Dismiss, "Dismiss")]),
            RequestKind::Approval { .. } => (
                MenuKind::Review(id),
                vec![row(Choice::Deny, "Deny"), row(Choice::Allow, "Allow once")],
            ),
        };
        self.open_menu(kind, rows, None);
        self.reflow_request();
        if let Some(menu) = &mut self.menu {
            menu.query = self.inbox.drafts.remove(&id).unwrap_or_default();
        }
    }

    pub(in crate::app) fn reflow_request(&mut self) {
        if let Some(menu) = &mut self.menu
            && let Some(id) = menu.kind.request()
            && let Some(request) = self.inbox.find(id)
        {
            menu.request = RequestView::new(request, self.size.0);
            if matches!(menu.kind, MenuKind::Review(_)) {
                menu.picker.clear_selection();
                menu.warning = (self.size.0 < 24 || self.size.1 < 6)
                    .then(|| "Enlarge to review (min 24×6)".into());
            }
        }
    }

    // Unlike other pickers, do not stage a selection while a bundled Enter
    // could still be waiting in the event queue or on the terminal itself.
    pub(in crate::app) fn pending_review(&mut self) -> Option<&mut super::Menu> {
        self.menu.as_mut().filter(|m| {
            matches!(m.kind, MenuKind::Review(_))
                && m.picker.selected().is_some()
                && m.picker.painted_selection().is_none()
        })
    }

    pub(super) fn request_key(&mut self, key: Key) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        let Some(id) = menu.kind.request() else {
            return false;
        };
        if matches!(key, BACK | CANCEL) {
            if self.inbox.find(id).is_some() && !menu.query.is_empty() {
                self.inbox
                    .drafts
                    .insert(id, std::mem::take(&mut menu.query));
            }
            let mut parent = menu.parent.take().map(|m| *m);
            if let Some(parent) = &mut parent {
                parent.all_rows = self.inbox.rows();
                parent.picker.replace(parent.all_rows.clone());
            }
            self.menu = parent;
            return true;
        }
        if self.inbox.find(id).is_none() {
            return true;
        }
        let page = menu.request.page as isize;
        let review = matches!(menu.kind, MenuKind::Review(_));
        if review && key != ACCEPT {
            menu.picker.clear_selection();
        }
        match key {
            Key::PageUp => menu.request.scroll(-page),
            Key::PageDown => menu.request.scroll(page),
            Key::Home => menu.request.scroll(-isize::MAX),
            Key::End => menu.request.scroll(isize::MAX),
            // Never arm Allow while part of the command is below the fold.
            Key::Down if review && !menu.request.at_end() => menu.request.scroll(page),
            Key::Up | Key::Down => {
                menu.picker.scroll_by(if key == Key::Up { -1 } else { 1 });
            }
            ACCEPT => {}
            _ => {
                menu.key(key);
            }
        }
        if key != ACCEPT {
            return true;
        }
        let Some(row) = menu.picker.painted_selection() else {
            return true;
        };
        let decision = match row.id {
            Choice::Reply if menu.warning.is_none() && !menu.query.trim().is_empty() => {
                Decision::Answer(menu.query.clone())
            }
            Choice::Decline => Decision::Decline,
            Choice::Dismiss => Decision::Dismiss,
            Choice::Deny => Decision::Deny,
            Choice::Allow if self.size.0 >= 24 && self.size.1 >= 6 && menu.request.at_end() => {
                Decision::AllowOnce
            }
            _ => return true,
        };
        let Some(host) = self.inbox.host.clone() else {
            return true;
        };
        match host.respond(id, decision) {
            Ok(()) => {
                self.menu = None;
                self.refresh_inbox(Some(&host));
            }
            Err(err) => menu.warning = Some(err.into()),
        }
        true
    }
}
