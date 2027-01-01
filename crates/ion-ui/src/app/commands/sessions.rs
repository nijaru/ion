use super::{Choice, Menu, MenuScreen, PickerRow, TuiApp};
use crate::SessionTarget;
use ion_agent::CancellationToken;
use ion_session::SqliteHistory;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(crate) const PAGE: usize = 50;

pub(super) enum SessionOp {
    Sort,
    Named,
    Path,
    Scope,
}

#[derive(Default)]
pub(in crate::app) struct SessionBrowser {
    all_folders: bool,
    pub(super) named_only: bool,
    pub show_path: bool,
    pub(super) window: Window,
}

impl SessionBrowser {
    pub(super) fn loading(&self) -> bool {
        self.window.loading || self.window.searching()
    }

    pub(super) fn title(&self) -> &'static str {
        match (self.all_folders, self.named_only) {
            (true, true) => "Sessions · all · named",
            (false, true) => "Sessions · folder · named",
            (true, false) => "Sessions · all",
            (false, false) => "Sessions · folder",
        }
    }
}

pub(super) struct Window {
    loading: bool,
    pub(super) newest: bool,
    limit: usize,
    remaining: bool,
    matches: Vec<usize>,
    // Only row indices survive a search batch, never conversation bodies.
    pending: VecDeque<usize>,
    generation: u64,
    changed: Instant,
    // After Load more, focus the first newly revealed match, unless the user moves first.
    next: Option<usize>,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            loading: true,
            newest: false,
            limit: PAGE,
            remaining: false,
            matches: Vec::new(),
            pending: VecDeque::new(),
            generation: 0,
            changed: Instant::now(),
            next: None,
        }
    }
}

impl Window {
    pub(super) fn reset_query(&mut self) {
        self.limit = PAGE;
        self.matches.clear();
        self.pending.clear();
        self.generation += 1;
        self.changed = Instant::now();
        self.next = None;
    }

    fn reset_scope(&mut self) {
        *self = Self {
            newest: self.newest,
            ..Self::default()
        };
    }

    fn expand(&mut self) {
        self.next = Some(self.matches.len().min(self.limit));
        self.limit = self.limit.saturating_add(PAGE);
    }

    fn request_page(&mut self, explicit: bool) {
        // Pause automatic preview reads when a page of misses is queued.
        // A filter edit or Load more can always request a fresh page.
        self.loading |= self.remaining
            && (self.newest
                || self.matches.len() < self.limit && (explicit || self.pending.len() < PAGE));
    }

    fn searching(&self) -> bool {
        // Later activity-ordered hits cannot change an already full page.
        self.pending.front().is_some_and(|&i| {
            self.newest || self.matches.len() < self.limit || i < self.matches[self.limit - 1]
        })
    }

    pub(super) fn has_more_row(&self) -> bool {
        self.matches.len() > self.limit
            || (self.remaining || !self.pending.is_empty())
                && (self.matches.len() == self.limit || self.next.is_some())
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
        let mut out = String::new();
        for word in text.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
        out.to_lowercase()
    } else {
        text.to_lowercase()
    }
}

fn missing<'a>(
    terms: &'a [&'a str],
    phrases: bool,
    label: &str,
    target: &SessionTarget,
) -> impl Iterator<Item = &'a str> {
    let fields = [
        label,
        &target.id.0,
        &target.path.to_string_lossy(),
        target.workspace.as_deref().unwrap_or_default(),
    ]
    .map(|field| normalize(field, phrases));
    terms
        .iter()
        .copied()
        .filter(move |term| !fields.iter().any(|f| f.contains(term)))
}

pub(in crate::app) struct Search {
    changed: Instant,
    query: String,
    rows: Vec<(usize, SessionTarget, String)>,
}

impl Search {
    pub(in crate::app) async fn run(self) -> (usize, Vec<usize>) {
        // Coalesce typing bursts, but don't delay subsequent batches.
        tokio::time::sleep_until((self.changed + Duration::from_millis(100)).into()).await;
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let count = self.rows.len();
        let hits = tokio::task::spawn_blocking(move || {
            let phrases = self.query.contains('"');
            let query = normalize(&self.query, phrases);
            let terms = search_terms(&query);
            let mut hits = Vec::new();
            for (i, target, label) in self.rows {
                if cancel.is_cancelled() {
                    break;
                }
                let mut left: Vec<_> = missing(&terms, phrases, &label, &target).collect();
                let found = SqliteHistory::any_message(
                    &target.path,
                    &target.id,
                    target.rev,
                    target.digest,
                    || cancel.is_cancelled(),
                    |text| {
                        let text = normalize(text, phrases);
                        left.retain(|term| !text.contains(term));
                        left.is_empty()
                    },
                );
                if matches!(found, Ok(true)) {
                    hits.push(i);
                }
            }
            hits
        })
        .await
        .unwrap_or_default();
        (count, hits)
    }
}

impl Menu {
    pub(super) fn update_sessions(&mut self, start: usize, preferred: Option<Choice>) {
        let phrases = self.query.contains('"');
        let query = normalize(&self.query, phrases);
        let terms = search_terms(&query);
        let MenuScreen::Sessions(browser) = &mut self.screen else {
            return;
        };
        let w = &mut browser.window;
        for (i, row) in self.all_rows.iter().enumerate().skip(start) {
            let Choice::Session(target) = &row.id else {
                continue;
            };
            if browser.named_only && !target.named {
                continue;
            }
            if terms.is_empty()
                || missing(&terms, phrases, &row.label, target)
                    .next()
                    .is_none()
            {
                w.matches.push(i);
            } else {
                w.pending.push_back(i);
            }
        }
        w.request_page(start == 0);
        self.show_sessions(preferred);
    }

    fn show_sessions(&mut self, preferred: Option<Choice>) {
        let MenuScreen::Sessions(browser) = &mut self.screen else {
            return;
        };
        let w = &mut browser.window;
        // Host pages arrive in activity order; creation order needs the whole index.
        if w.newest && w.remaining {
            self.picker.replace(Vec::new());
            return;
        }
        if w.newest {
            w.matches.sort_by_key(|&i| match &self.all_rows[i].id {
                Choice::Session(s) => (std::cmp::Reverse(s.creation_key()), i),
                _ => unreachable!(),
            });
        }
        // A late message hit can push the highlighted session just past
        // the page edge. Keep it visible instead of falling back to row one.
        if let Some(id @ Choice::Session(_)) = &preferred
            && let Some(index) = w.matches.iter().position(|&i| self.all_rows[i].id == *id)
        {
            w.limit = w.limit.max(index + 1);
        }
        let loading = w.loading || w.searching();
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
                if loading {
                    rows.get(i)
                } else {
                    rows.get(i).or(rows.last())
                }
            })
            .map(|r| r.id.clone());
        if next.is_some() || !loading {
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
        // If the final miss removed Load more before it was activated,
        // require navigation rather than turning Enter into a resume.
        if preferred == Some(Choice::MoreSessions) && next.is_none() {
            self.picker.replace(rows);
        } else {
            self.picker.reset(rows, next.or(preferred).as_ref());
        }
    }

    pub(super) fn more_sessions(&mut self) {
        let MenuScreen::Sessions(browser) = &mut self.screen else {
            return;
        };
        browser.window.expand();
        browser.window.request_page(true);
        self.show_sessions(Some(Choice::MoreSessions));
    }
}

impl TuiApp {
    pub(super) fn session_op(&mut self, op: SessionOp) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let MenuScreen::Sessions(browser) = &mut menu.screen else {
            return;
        };
        match op {
            SessionOp::Sort => {
                // Ordering doesn't change which messages match. Keep the
                // in-flight batch and the rows already checked at this cut.
                let w = &mut browser.window;
                w.newest = !w.newest;
                if !w.newest {
                    w.matches.sort_unstable();
                }
                w.limit = PAGE;
                w.next = None;
                w.request_page(true);
                menu.show_sessions(None);
            }
            SessionOp::Named => {
                browser.named_only = !browser.named_only;
                menu.query_changed();
            }
            SessionOp::Path => browser.show_path = !browser.show_path,
            SessionOp::Scope => {
                self.session.menu_token += 1;
                menu.token = self.session.menu_token;
                menu.warning = None;
                browser.all_folders = !browser.all_folders;
                browser.window.reset_scope();
                menu.clear_rows();
            }
        }
    }

    pub(in crate::app) fn start_sessions(&mut self) {
        self.ui.status = None;
        self.open_menu(
            MenuScreen::Sessions(SessionBrowser::default()),
            Vec::new(),
            None,
        );
    }

    pub(in crate::app) fn sessions_scope(&self) -> Option<u64> {
        self.session
            .menu
            .as_ref()
            .filter(|m| matches!(m.screen, MenuScreen::Sessions(_)))
            .map(|m| m.token)
    }

    pub(in crate::app) fn sessions_request(&self) -> Option<(u64, bool)> {
        let menu = self.session.menu.as_ref()?;
        let MenuScreen::Sessions(browser) = &menu.screen else {
            return None;
        };
        browser
            .window
            .loading
            .then_some((menu.token, browser.all_folders))
    }

    pub(in crate::app) fn session_search_key(&self) -> Option<(u64, u64)> {
        let menu = self.session.menu.as_ref()?;
        let MenuScreen::Sessions(browser) = &menu.screen else {
            return None;
        };
        let w = &browser.window;
        w.searching().then_some((menu.token, w.generation))
    }

    pub(in crate::app) fn session_search(&self) -> Option<Search> {
        let menu = self.session.menu.as_ref()?;
        let MenuScreen::Sessions(browser) = &menu.screen else {
            return None;
        };
        let w = &browser.window;
        let rows = w
            .pending
            .iter()
            .take(16)
            .map(|&i| {
                let row = &menu.all_rows[i];
                let Choice::Session(target) = &row.id else {
                    unreachable!()
                };
                (i, target.clone(), row.label.clone())
            })
            .collect();
        Some(Search {
            changed: w.changed,
            query: menu.query.clone(),
            rows,
        })
    }

    pub(in crate::app) fn searched_sessions(
        &mut self,
        key: (u64, u64),
        count: usize,
        hits: Vec<usize>,
    ) {
        if self.session_search_key() != Some(key) {
            return;
        }
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let MenuScreen::Sessions(browser) = &mut menu.screen else {
            return;
        };
        let w = &mut browser.window;
        w.pending.drain(..count);
        let changed = !hits.is_empty();
        w.matches.extend(hits);
        if changed && !w.newest {
            w.matches.sort_unstable();
        }
        w.request_page(false);
        if !changed && w.searching() {
            // No row changed. Keep the current selection's paint receipt.
            return;
        }
        let preferred = menu.picker.selected().map(|r| r.id.clone());
        menu.show_sessions(preferred);
        self.session.scheduler.immediate();
    }

    pub(in crate::app) fn sessions_loaded(
        &mut self,
        token: u64,
        result: Result<Vec<PickerRow<SessionTarget>>, String>,
        more: bool,
    ) {
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        let MenuScreen::Sessions(browser) = &mut menu.screen else {
            return;
        };
        if menu.token != token || !browser.window.loading {
            return;
        }
        match result {
            Ok(rows) => {
                let preferred = menu.picker.selected().map(|r| r.id.clone());
                let start = menu.all_rows.len();
                menu.all_rows.extend(Choice::rows(rows, Choice::Session));
                browser.window.loading = false;
                browser.window.remaining = more;
                menu.update_sessions(start, preferred);
            }
            Err(err) => {
                browser.window.loading = false;
                browser.window.remaining = false;
                menu.clear_rows();
                let suffix = self.restore_queue_suffix();
                self.action_failed(format!("Could not load sessions: {err}{suffix}"));
            }
        }
        self.session.scheduler.immediate();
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
