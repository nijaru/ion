use super::{Choice, Menu, MenuKind, PickerRow, TuiApp};
use crate::SessionTarget;

pub(crate) const PAGE: usize = 50;

pub(super) struct Window {
    pub(super) newest: bool,
    limit: usize,
    remaining: bool,
    matches: Vec<usize>,
    // After Load more, focus the first newly revealed match, unless the user moves first.
    next: Option<usize>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            newest: false,
            limit: PAGE,
            remaining: false,
            matches: Vec::new(),
            next: None,
        }
    }
}

impl Window {
    pub(super) fn reset_query(&mut self) {
        self.limit = PAGE;
        self.matches.clear();
        self.next = None;
    }

    pub(super) fn reset_scope(&mut self) {
        *self = Self {
            newest: self.newest,
            ..Self::default()
        };
    }

    fn expand(&mut self) {
        self.next = Some(self.matches.len().min(self.limit));
        self.limit = self.limit.saturating_add(PAGE);
    }

    pub(super) fn has_more_row(&self) -> bool {
        self.matches.len() > self.limit
            || self.remaining && (self.matches.len() == self.limit || self.next.is_some())
    }
}

fn search_terms(query: &str) -> Vec<&str> {
    if !query.matches('"').count().is_multiple_of(2) {
        return query.split_whitespace().collect();
    }
    let mut terms = Vec::new();
    for (i, part) in query.split('"').enumerate() {
        if i % 2 == 0 {
            terms.extend(part.split_whitespace());
        } else if !part.trim().is_empty() {
            terms.push(part.trim());
        }
    }
    terms
}

fn normalize(text: &str, phrases: bool) -> String {
    if phrases {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    } else {
        text.to_lowercase()
    }
}

impl Menu {
    pub(super) fn update_sessions(&mut self, start: usize, preferred: Option<Choice>) {
        let phrases = self.query.contains('"');
        let query = normalize(&self.query, phrases);
        let terms = search_terms(&query);
        let w = &mut self.sessions;
        for (i, row) in self.all_rows.iter().enumerate().skip(start) {
            let Choice::Session(target) = &row.id else {
                continue;
            };
            if self.named_only && !target.named {
                continue;
            }
            if terms.is_empty() {
                w.matches.push(i);
                continue;
            }
            let fields = [
                row.label.as_str(),
                &target.id.0,
                &target.path.to_string_lossy(),
                target.workspace.as_deref().unwrap_or_default(),
            ]
            .map(|field| normalize(field, phrases));
            if terms
                .iter()
                .all(|term| fields.iter().any(|f| f.contains(term)))
            {
                w.matches.push(i);
            }
        }
        // Host pages arrive in activity order; creation order needs the whole index.
        if w.newest && w.remaining {
            self.loading = true;
            self.picker.replace(Vec::new());
            return;
        }
        if w.newest && start < self.all_rows.len() {
            w.matches.sort_by_key(|&i| match &self.all_rows[i].id {
                Choice::Session(s) => std::cmp::Reverse(s.creation_key()),
                _ => unreachable!(),
            });
        }
        self.loading |= w.remaining && w.matches.len() < w.limit;
        let mut rows: Vec<_> = w
            .matches
            .iter()
            .take(w.limit)
            .map(|&i| self.all_rows[i].clone())
            .collect();
        if preferred != Some(Choice::MoreSessions) {
            w.next = None;
        }
        let next = w
            .next
            .and_then(|i| {
                if self.loading {
                    rows.get(i)
                } else {
                    rows.get(i).or(rows.last())
                }
            })
            .map(|r| r.id.clone());
        if next.is_some() || !self.loading {
            w.next = None;
        }
        if w.has_more_row() {
            rows.push(PickerRow {
                id: Choice::MoreSessions,
                label: if w.next.is_some() {
                    "Loading more…"
                } else {
                    "Load more sessions…"
                }
                .into(),
                available: w.next.is_none(),
            });
        }
        self.picker.select(
            next.or(preferred)
                .filter(|id| rows.iter().any(|r| &r.id == id)),
        );
        self.picker.replace(rows);
    }

    pub(super) fn more_sessions(&mut self) {
        self.sessions.expand();
        self.update_sessions(self.all_rows.len(), Some(Choice::MoreSessions));
    }
}

impl TuiApp {
    pub(in crate::app) fn start_sessions(&mut self) {
        self.status = None;
        self.open_menu(MenuKind::Sessions, Vec::new(), None);
    }

    pub(in crate::app) fn sessions_scope(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|m| m.kind == MenuKind::Sessions)
            .map(|m| m.token)
    }

    pub(in crate::app) fn sessions_request(&self) -> Option<(u64, bool)> {
        self.menu
            .as_ref()
            .filter(|m| m.kind == MenuKind::Sessions && m.loading)
            .map(|m| (m.token, m.all_folders))
    }

    pub(in crate::app) fn sessions_loaded(
        &mut self,
        token: u64,
        result: Result<Vec<PickerRow<SessionTarget>>, String>,
        more: bool,
    ) {
        let Some(menu) = self
            .menu
            .as_mut()
            .filter(|m| m.kind == MenuKind::Sessions && m.loading && m.token == token)
        else {
            return;
        };
        match result {
            Ok(rows) => {
                let preferred = menu.picker.selected().map(|r| r.id.clone());
                let start = menu.all_rows.len();
                menu.all_rows.extend(Choice::rows(rows, Choice::Session));
                menu.loading = false;
                menu.sessions.remaining = more;
                menu.update_sessions(start, preferred);
            }
            Err(err) => {
                self.menu = None;
                self.status = Some(format!(
                    "Could not load sessions: {err}{}",
                    self.restore_queue_suffix()
                ));
                self.update_complete();
            }
        }
        self.scheduler.immediate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanding_a_sparse_window_anchors_at_its_visible_match_count() {
        let mut w = Window {
            matches: vec![10, 24],
            ..Window::default()
        };
        w.expand();
        assert_eq!(w.next, Some(2));
    }
}
