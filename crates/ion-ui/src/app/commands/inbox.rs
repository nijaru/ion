use std::{collections::HashMap, sync::Arc};

use ion_agent::{Decision, DecisionInbox, HumanRequest, RequestKind};
use uuid::Uuid;

use super::{Choice, Key, MenuKind, PickerRow, TuiApp, prompts::preview};
use crate::app::keys::*;

#[derive(Default)]
pub(in crate::app) struct Inbox {
    host: Option<DecisionInbox>,
    pending: Vec<Arc<HumanRequest>>,
    drafts: HashMap<Uuid, String>,
}

impl Inbox {
    fn find(&self, id: Uuid) -> Option<&HumanRequest> {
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
        let waiting = self.pending.len() - notes;
        let counts = match (waiting, notes) {
            (0, n) => format!("{n} FYI"),
            (n, 0) => format!("{n} waiting"),
            (n, m) => format!("{n} waiting · {m} FYI"),
        };
        Some(format!("Alt+R · {counts} · /inbox"))
    }

    fn rows(&self) -> Vec<PickerRow<Choice>> {
        self.pending
            .iter()
            .map(|r| {
                let (kind, text) = match &r.kind {
                    RequestKind::Approval { call, .. } => ("Review", &call.tool),
                    RequestKind::Note { text, .. } => ("FYI", text),
                    RequestKind::Question { text, .. } => ("Question", text),
                };
                let draft = if self.drafts.contains_key(&r.id) {
                    " · draft"
                } else {
                    ""
                };
                let prefix = format!("{kind}{draft} · {} · ", r.session.short());
                PickerRow {
                    id: Choice::Request(r.id),
                    label: preview(prefix, text, 0),
                    available: true,
                }
            })
            .collect()
    }
}

impl MenuKind {
    fn request(self) -> Option<Uuid> {
        match self {
            Self::Question(id) | Self::Review(id) | Self::Note(id) => Some(id),
            _ => None,
        }
    }
}

fn content(request: &HumanRequest, width: u16) -> Vec<PickerRow<Choice>> {
    let mut rows = Vec::new();
    let w = crate::display::content_width(width)
        .saturating_sub(2)
        .max(8);
    let mut push = |label: String| {
        rows.push(PickerRow {
            id: Choice::RequestLine(rows.len()),
            label,
            available: true,
        })
    };
    let header = format!(
        "{} · turn {} · {:?}",
        request.session.short(),
        request.turn.0,
        request.cwd
    );
    match &request.kind {
        RequestKind::Question { text, .. } | RequestKind::Note { text, .. } => {
            for s in [&header, text] {
                for range in crate::view::flow(s, w) {
                    push(s[range].into());
                }
            }
        }
        RequestKind::Approval { call, reason } => {
            // Do not reflow commands at spaces, elide a suffix, or let a
            // control or bidi character change the meaning of an action.
            for line in [
                header,
                format!("{reason:?} · {:?}", call.tool),
                call.args.to_string(),
            ] {
                let mut ascii = String::new();
                for c in line.chars() {
                    if c.is_ascii_graphic() || c == ' ' {
                        ascii.push(c);
                    } else {
                        ascii.extend(c.escape_unicode());
                    }
                }
                for part in ascii.as_bytes().chunks(usize::from(w)) {
                    push(String::from_utf8_lossy(part).into_owned());
                }
            }
            rows.push(PickerRow {
                id: Choice::Allow,
                label: "Allow once · Ctrl+S".into(),
                available: true,
            });
        }
    }
    rows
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
            } else if let Some(id) = menu.kind.request() {
                menu.detail = self.inbox.badge();
                if self.inbox.find(id).is_some() {
                    self.scheduler.immediate();
                    return;
                }
                // Keep a cancelled editor in place until explicitly closed.
                // Never route a buffered reply into a different request or draft.
                menu.warning = Some("Request closed · Esc to return".into());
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
        let kind = match request.kind {
            RequestKind::Question { .. } => MenuKind::Question(id),
            RequestKind::Note { .. } => MenuKind::Note(id),
            RequestKind::Approval { .. } => MenuKind::Review(id),
        };
        self.open_menu(kind, content(request, self.size.0), None);
        if let Some(menu) = &mut self.menu {
            menu.detail = self.inbox.badge();
            menu.query = self.inbox.drafts.remove(&id).unwrap_or_default();
        }
    }

    pub(in crate::app) fn reflow_request(&mut self) {
        if let Some(menu) = &mut self.menu
            && let Some(id) = menu.kind.request()
            && let Some(request) = self.inbox.find(id)
        {
            menu.all_rows = content(request, self.size.0);
            menu.picker.reset(menu.all_rows.clone(), None);
        }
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
        if !menu.confirms(key) {
            menu.key(key);
            return true;
        }
        let Some(row) = menu.picker.painted_selection() else {
            return true;
        };
        let decision = match (menu.kind, key) {
            (MenuKind::Question(_), ACCEPT) if !menu.query.trim().is_empty() => {
                Decision::Answer(menu.query.clone())
            }
            (MenuKind::Question(_), EXIT) => Decision::Decline,
            (MenuKind::Note(_), ACCEPT) => Decision::Dismiss,
            (MenuKind::Review(_), EXIT) => Decision::Deny,
            (MenuKind::Review(_), SAVE)
                if row.id == Choice::Allow && self.size.0 >= 24 && self.size.1 >= 6 =>
            {
                Decision::AllowOnce
            }
            (MenuKind::Review(_), SAVE | ACCEPT) => {
                menu.warning =
                    Some("Review the action; select Allow once and press Ctrl+S (min 24×6)".into());
                return true;
            }
            _ => return true,
        };
        let Some(host) = self.inbox.host.clone() else {
            return true;
        };
        match host.respond(id, decision) {
            Ok(()) => {
                self.menu = None;
                self.status = Some("Inbox updated".into());
                self.refresh_inbox(Some(&host));
            }
            Err(err) => menu.warning = Some(err.into()),
        }
        true
    }
}
