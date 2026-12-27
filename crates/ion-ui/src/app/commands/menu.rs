use crate::app::keys::*;
use unicode_segmentation::UnicodeSegmentation;

use super::{Choice, Key, Menu, MenuKind, models};

impl Menu {
    pub(in crate::app) fn refresh_effort(&mut self, meta: crate::ModelMeta) {
        let Some(Choice::Thinking(current)) = self.picker.selected().map(|r| &r.id) else {
            return;
        };
        let selected = Choice::Thinking(*current);
        for row in &mut self.all_rows {
            if let Choice::Thinking(level) = row.id {
                row.label = super::effort_label(level, meta);
            }
        }
        self.picker.reset(self.all_rows.clone(), Some(&selected));
    }

    pub fn filterable(&self) -> bool {
        !matches!(
            self.kind,
            MenuKind::Thinking
                | MenuKind::Speed
                | MenuKind::Manage
                | MenuKind::Discard
                | MenuKind::Agent
                | MenuKind::Inbox
                | MenuKind::Note(_)
                | MenuKind::Review(_)
                | MenuKind::Job(_)
        )
    }

    pub fn placeholder(&self) -> &'static str {
        match self.kind {
            MenuKind::Model | MenuKind::Scoped => "Search models…",
            MenuKind::Settings => "Type to filter · tools display status context",
            MenuKind::Fork | MenuKind::Prompts => "Search prompts…",
            MenuKind::Tree => "Search branches and prompts…",
            MenuKind::Question(_) => "Reply · recorded and sent to the model",
            MenuKind::ControlInput => "Type one line…",
            MenuKind::Sessions => "Search sessions…",
            MenuKind::Help => "Search actions, keys or commands…",
            _ => "Type to filter…",
        }
    }

    pub fn heading(&self, width: u16) -> String {
        let title = self.title();
        let Some(scope) = &self.scope else {
            return title;
        };
        scope.heading(title, width, self.loading)
    }

    // Control menus keep the source row frozen while the live roster changes.
    pub(super) fn target_label(&self) -> Option<&str> {
        Some(&self.parent.as_ref()?.picker.selected()?.label)
    }

    pub fn title(&self) -> String {
        let title = match self.kind {
            MenuKind::Model => "Model",
            MenuKind::ModelProvider => "Filter by provider",
            MenuKind::Scoped => "Selected models",
            MenuKind::Thinking => "Thinking",
            MenuKind::Speed => "Speed",
            MenuKind::Settings => "Settings",
            MenuKind::Providers => "Providers",
            MenuKind::Manage => return self.provider_id().unwrap_or_default(),
            MenuKind::Login => "Sign in to a provider",
            MenuKind::Help => "Shortcuts and commands",
            MenuKind::SessionInfo => "Session information",
            MenuKind::Logout => "Remove stored credentials",
            MenuKind::Sessions if self.named_only && self.all_folders => "Sessions · all · named",
            MenuKind::Sessions if self.named_only => "Sessions · folder · named",
            MenuKind::Sessions if self.all_folders => "Sessions · all",
            MenuKind::Sessions => "Sessions · folder",
            MenuKind::Fork => "Fork session",
            MenuKind::Tree => "Session tree",
            MenuKind::Commands if self.job_count() != 0 => "Commands",
            MenuKind::Commands => "Command history",
            MenuKind::Discard => "Discard memory-only conversation?",
            MenuKind::Inbox => "Inbox · all tasks",
            MenuKind::Question(_) => return "Question".into(),
            MenuKind::Review(_) => return "Review".into(),
            MenuKind::Note(_) => return "FYI".into(),
            MenuKind::Job(_) => "Command controls",
            MenuKind::Agents => "Active agents",
            MenuKind::Agent => self.target_label().unwrap_or("Agent controls"),
            MenuKind::ControlInput => return "Send input".into(),
            MenuKind::Changes => "Recorded edits and writes",
            MenuKind::Prompts => "Prompt history",
        };
        let mut title: String = if self.loading {
            format!("{title} (loading)")
        } else if let Some((i, n)) = self.picker.position() {
            if self.kind == MenuKind::Sessions && self.sessions.has_more_row() {
                let shown = n - 1;
                if i > shown {
                    format!("{title} ({shown} shown)")
                } else {
                    format!("{title} ({i}/{shown} shown)")
                }
            } else {
                format!("{title} ({i}/{n})")
            }
        } else {
            title.into()
        };
        if self.kind == MenuKind::Sessions {
            title.push_str(if self.sessions.newest {
                " · Newest created"
            } else {
                " · Recent activity"
            });
        }
        if let Some(provider) = &self.models.filter {
            title.push_str(" · ");
            title.push_str(provider);
        }
        if self.scoped_rows.is_some() {
            title.push_str(if self.show_all_models {
                " · All"
            } else {
                " · Selected"
            });
        }
        title
    }

    pub fn description(&self) -> Option<&str> {
        if let Some(detail) = &self.detail {
            return Some(detail);
        }
        let row = self.picker.selected()?;
        match row.id {
            Choice::Setting(setting) => Some(setting.description()),
            _ => None,
        }
    }

    pub fn empty_text(&self) -> &'static str {
        if self.loading {
            if matches!(self.kind, MenuKind::Model | MenuKind::Scoped) {
                "Discovering models…"
            } else if self.kind == MenuKind::Tree {
                "Loading session tree…"
            } else if !self.all_rows.is_empty() && !self.query.trim().is_empty() {
                "Searching older sessions…"
            } else {
                "Loading sessions…"
            }
        } else if self.scoped_rows.is_some() && !self.show_all_models {
            "No matches in selection"
        } else if self.kind == MenuKind::Model && self.query.trim().is_empty() {
            "No models configured"
        } else if self.kind == MenuKind::Scoped && self.all_rows.is_empty() {
            "No models configured · Use /providers"
        } else if self.named_only && self.query.trim().is_empty() {
            "No named sessions · Ctrl+N to show all"
        } else if matches!(self.kind, MenuKind::Job(_)) {
            "Command unavailable"
        } else if self.kind == MenuKind::Inbox {
            "No pending requests"
        } else if self.kind == MenuKind::Commands && self.all_rows.is_empty() {
            "No shell commands recorded"
        } else if self.kind == MenuKind::Agent {
            "Agent unavailable"
        } else if self.kind == MenuKind::Agents && self.all_rows.is_empty() {
            "No active agents"
        } else if self.kind == MenuKind::Prompts && self.all_rows.is_empty() {
            "No prompts yet"
        } else if self.kind == MenuKind::Sessions && self.all_rows.is_empty() {
            "No saved sessions"
        } else {
            "No matches"
        }
    }

    pub(super) fn matching_rows(&self) -> Vec<super::PickerRow<Choice>> {
        let query = self.query.to_lowercase();
        self.all_rows
            .iter()
            .filter(|row| query.is_empty() || row.label.to_lowercase().contains(&query))
            .cloned()
            .collect()
    }

    pub(in crate::app) fn filter(&mut self, preferred: Option<Choice>) {
        if self.kind == MenuKind::Sessions {
            self.sessions.reset_query();
            self.update_sessions(0, preferred);
            return;
        }
        let mut rows: Vec<_> = if matches!(
            self.kind,
            MenuKind::Prompts | MenuKind::Fork | MenuKind::Tree
        ) {
            super::prompts::filter(&self.all_rows, &self.query)
        } else if self.kind == MenuKind::Model {
            let source = self.model_source();
            if self.query.trim().is_empty() && (self.show_all_models || self.scoped_rows.is_none())
            {
                source.to_vec()
            } else {
                models::rank_in(source, &self.all_rows, &self.query)
            }
        } else if self.kind == MenuKind::Scoped {
            models::rank_in(&self.all_rows, &self.all_rows, &self.query)
        } else if self.kind == MenuKind::Settings
            && let Some(section) = super::Setting::section(&self.query)
        {
            self.all_rows
                .iter()
                .filter(|row| matches!(row.id, Choice::Setting(s) if section.contains(&s)))
                .cloned()
                .collect()
        } else {
            let mut matches = self.matching_rows();
            if matches.is_empty() && self.kind == MenuKind::Settings {
                let query = self.query.to_lowercase();
                matches.extend(
                    self.all_rows
                        .iter()
                        .filter(|row| match row.id {
                            Choice::Setting(s) => s.description().to_lowercase().contains(&query),
                            _ => false,
                        })
                        .cloned(),
                );
            }
            matches
        };
        if self.kind == MenuKind::Model {
            if let Some(provider) = &self.models.filter {
                if self.providers().any(|p| p == provider) {
                    rows.retain(|row| {
                        matches!(&row.id, Choice::Model(id) if id.split_once('/').is_some_and(|(p,_)| p == provider))
                    });
                } else {
                    self.models.filter = None;
                }
            }
            self.models.measure_rows(&rows);
        } else if self.kind == MenuKind::Scoped {
            self.models.measure_rows(&rows);
        }
        let mut preferred = preferred.as_ref();
        if self.kind == MenuKind::Model && self.query.trim().is_empty() {
            preferred = preferred
                .filter(|id| rows.iter().any(|row| &row.id == *id))
                .or_else(|| {
                    [self.active.as_ref(), self.default_model.as_ref()]
                        .into_iter()
                        .flatten()
                        .find(|id| rows.iter().any(|r| r.available && &r.id == *id))
                });
        }
        if self.kind == MenuKind::Fork {
            self.picker.reset_last(rows);
        } else {
            self.picker.reset(rows, preferred);
        }
    }

    pub(super) fn toggle_model_scope(&mut self) {
        if self.scoped_rows.is_some() {
            self.show_all_models = !self.show_all_models;
            self.models.filter = None;
            let selected = self.picker.selected().map(|row| row.id.clone());
            self.filter(selected);
        }
    }

    pub(super) fn query_changed(&mut self) {
        if matches!(self.kind, MenuKind::Question(_) | MenuKind::ControlInput) {
            self.warning = None;
            self.picker.key(Key::Home);
            self.picker.invalidate_paint();
            return;
        }
        self.models.navigated = false;
        let preferred = match self.kind {
            MenuKind::Model
            | MenuKind::Scoped
            | MenuKind::Prompts
            | MenuKind::Fork
            | MenuKind::Changes
            | MenuKind::Commands
            | MenuKind::Agents => None,
            MenuKind::ModelProvider
            | MenuKind::Providers
            | MenuKind::Sessions
            | MenuKind::Login
            | MenuKind::Logout
                if !self.query.trim().is_empty() =>
            {
                None
            }
            _ => self.picker.selected().map(|row| row.id.clone()),
        };
        self.filter(preferred);
    }

    pub fn paste(&mut self, text: &str) {
        if matches!(self.kind, MenuKind::Review(_)) {
            self.picker.clear_selection();
        }
        if !self.filterable() {
            return;
        }
        if self.kind == MenuKind::ControlInput {
            let max = match self.picker.selected().map(|row| &row.id) {
                Some(Choice::SendLine(_)) => 65535, // reserve a byte for the newline
                _ => 100 * 1024,
            };
            if text.chars().any(char::is_control) || self.query.len() + text.len() > max {
                self.warning = Some(format!("Enter one line up to {max} bytes"));
                return;
            }
            self.query.push_str(text);
            self.query_changed();
            return;
        }
        const MAX: usize = 4096;
        let before = self.query.len();
        if matches!(self.kind, MenuKind::Question(_)) && text.len() > MAX - before {
            self.picker.key(Key::Home);
            self.warning = Some("Reply exceeds 4096 bytes · edit before sending".into());
            return;
        }
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                chars.next_if_eq(&'\n');
            }
            let c = if c.is_whitespace() { ' ' } else { c };
            if c.is_control() {
                continue;
            }
            if self.query.len() + c.len_utf8() > MAX {
                break;
            }
            self.query.push(c);
        }
        if self.query.len() != before {
            self.query_changed();
        }
    }

    // A secondary confirmation needs the same painted row as Enter.
    pub(in crate::app) fn confirms(&self, key: Key) -> bool {
        (matches!(key, EFFORT | Key::Backspace)
            && self.kind == MenuKind::Thinking
            && self.staged().is_none())
            || matches!(
                (self.kind, key),
                (_, ACCEPT)
                    | (MenuKind::Model | MenuKind::Thinking | MenuKind::Speed, SAVE)
                    | (MenuKind::Changes, REVISE)
            )
    }

    pub(super) fn key(&mut self, key: Key) -> Option<Choice> {
        if self.kind == MenuKind::Prompts && matches!(key, OLDER | NEWER) {
            self.picker.scroll_by(if key == OLDER { 1 } else { -1 });
            return None;
        }
        // Never interpret the space in a filter like "web search" as
        // permission to change a tool. Enter toggles with or without a filter.
        if self.kind == MenuKind::Settings
            && (matches!(key, ACCEPT | OFF | ON)
                || (self.query.is_empty() && key == Key::Char(' ')))
        {
            return Some(self.picker.selected()?.id.clone());
        }
        if self.kind == MenuKind::Thinking && self.staged().is_none() {
            if key == EFFORT && !self.models.navigated {
                self.picker.painted_selection()?;
                let (position, count) = self.picker.position()?;
                return Some(self.picker.rows()[position % count].id.clone());
            }
            let before = self.picker.position();
            let result = self
                .picker
                .key(if matches!(key, EFFORT | SAVE | Key::Backspace) {
                    ACCEPT
                } else {
                    key
                });
            self.models.navigated |= before != self.picker.position();
            return result;
        }
        if self.confirms(key) {
            if self.kind == MenuKind::ControlInput
                && (self.warning.is_some()
                    || self.query.is_empty()
                    || (matches!(self.picker.selected()?.id, Choice::SteerAgent(_))
                        && self.query.trim().is_empty()))
            {
                return None;
            }
            return self.picker.key(Key::Enter);
        }
        if self.filterable() {
            let before = self.query.len();
            match key {
                Key::Char(c) if !c.is_control() => {
                    self.paste(c.encode_utf8(&mut [0; 4]));
                    return None;
                }
                Key::Backspace => {
                    if let Some((i, _)) = self.query.grapheme_indices(true).next_back() {
                        self.query.truncate(i);
                    }
                }
                CLEAR => self.query.clear(),
                Key::Ctrl('w') => {
                    let text = self.query.trim_end();
                    let n = text
                        .rsplit_once(char::is_whitespace)
                        .map_or(0, |(head, _)| head.trim_end().len());
                    self.query.truncate(n);
                }
                _ => {
                    let before = self.picker.position();
                    let result = self.picker.key(key);
                    self.models.navigated |= before != self.picker.position();
                    return result;
                }
            }
            if self.query.len() != before {
                self.query_changed();
            }
            None
        } else {
            self.picker.key(key)
        }
    }
}
