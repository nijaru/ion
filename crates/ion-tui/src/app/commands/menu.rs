use unicode_segmentation::UnicodeSegmentation;

use super::{Choice, Key, Menu, MenuKind, models};

impl Menu {
    pub fn filterable(&self) -> bool {
        self.kind != MenuKind::Thinking
    }

    pub fn placeholder(&self) -> String {
        if self.kind == MenuKind::Model {
            let rows = self
                .scoped_rows
                .as_deref()
                .filter(|_| !self.show_all_models)
                .unwrap_or(&self.all_rows[..self.browse_len]);
            let providers = rows
                .iter()
                .filter(|row| row.available)
                .filter_map(|row| match &row.id {
                    Choice::Model(id) => id.split_once('/').map(|(p, _)| p),
                    _ => None,
                })
                .collect::<std::collections::BTreeSet<_>>();
            if providers.len() > 1 {
                return format!(
                    "Filter · {}",
                    providers.into_iter().collect::<Vec<_>>().join(", ")
                );
            }
            return "Search by provider or model…".into();
        }
        "Type to filter…".into()
    }

    pub fn title(&self) -> String {
        let title = match self.kind {
            MenuKind::Model => "Model",
            MenuKind::Scoped => "Scoped models",
            MenuKind::Thinking => "Thinking",
            MenuKind::Settings => "Settings",
            MenuKind::Login => "Sign in to a provider",
            MenuKind::Help => "Keyboard shortcuts",
            MenuKind::SessionInfo => "Session information",
            MenuKind::Logout => "Remove stored credentials",
            MenuKind::Sessions if self.named_only && self.all_folders => "Sessions · all · named",
            MenuKind::Sessions if self.named_only => "Sessions · folder · named",
            MenuKind::Sessions if self.all_folders => "Sessions · all",
            MenuKind::Sessions => "Sessions · folder",
            MenuKind::Fork => "Fork session",
            MenuKind::Tree => "Session tree",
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
        if self.scoped_rows.is_some() {
            title.push_str(if self.show_all_models {
                " · All"
            } else {
                " · Scoped"
            });
        }
        title
    }

    pub fn description(&self) -> Option<&'static str> {
        let row = self.picker.selected()?;
        match row.id {
            Choice::Model(_) if !row.available && self.scoped_rows.is_some() => Some(
                "Tab scope · Unavailable: check /login or route configuration · Ctrl+L sign in",
            ),
            Choice::Model(_) if !row.available => {
                Some("Unavailable: check /login or route configuration · Ctrl+L sign in")
            }
            Choice::Setting(setting) => Some(setting.description()),
            _ => None,
        }
    }

    pub fn empty_text(&self) -> &'static str {
        if self.loading {
            if self.kind == MenuKind::Model {
                "Discovering models…"
            } else if self.kind == MenuKind::Tree {
                "Loading session tree…"
            } else if !self.all_rows.is_empty() && !self.query.trim().is_empty() {
                "Searching older sessions…"
            } else {
                "Loading sessions…"
            }
        } else if self.scoped_rows.is_some() && !self.show_all_models {
            "No scoped matches · Tab for all"
        } else if self.kind == MenuKind::Model && self.query.trim().is_empty() {
            "No models configured · Try ion use"
        } else if self.named_only && self.query.trim().is_empty() {
            "No named sessions · Ctrl+N to show all"
        } else if self.kind == MenuKind::Sessions && self.all_rows.is_empty() {
            "No saved sessions"
        } else {
            "No matches"
        }
    }

    pub(in crate::app) fn filter(&mut self, preferred: Option<Choice>) {
        if self.kind == MenuKind::Sessions {
            self.sessions.reset_query();
            self.update_sessions(0, preferred);
            return;
        }
        let rows: Vec<_> = if self.kind == MenuKind::Model {
            let source = self
                .scoped_rows
                .as_ref()
                .filter(|_| !self.show_all_models)
                .unwrap_or(&self.all_rows);
            if self.query.trim().is_empty() && (self.show_all_models || self.scoped_rows.is_none())
            {
                self.all_rows[..self.browse_len].to_vec()
            } else {
                models::rank_in(source, &self.all_rows, &self.query)
            }
        } else {
            let query = self.query.to_lowercase();
            self.all_rows
                .iter()
                .filter(|row| {
                    if query.is_empty() {
                        true
                    } else if self.kind == MenuKind::Scoped
                        && let Choice::Model(id) = &row.id
                    {
                        id.to_lowercase().contains(&query)
                    } else {
                        row.label.to_lowercase().contains(&query)
                    }
                })
                .cloned()
                .collect()
        };
        self.picker
            .select(preferred.filter(|id| rows.iter().any(|row| &row.id == id)));
        self.picker.replace(rows);
    }

    pub(super) fn toggle_model_scope(&mut self) {
        if self.scoped_rows.is_some() {
            self.show_all_models = !self.show_all_models;
            let selected = self.picker.selected().map(|row| row.id.clone());
            self.filter(selected);
        }
    }

    pub(super) fn query_changed(&mut self) {
        let preferred = match self.kind {
            MenuKind::Model if self.query.trim().is_empty() => self
                .active
                .clone()
                .filter(|id| self.all_rows.iter().any(|r| r.available && &r.id == id)),
            MenuKind::Model => None,
            MenuKind::Sessions | MenuKind::Login | MenuKind::Logout
                if !self.query.trim().is_empty() =>
            {
                None
            }
            _ => self.picker.selected().map(|row| row.id.clone()),
        };
        self.filter(preferred);
    }

    pub fn paste(&mut self, text: &str) {
        if !self.filterable() {
            return;
        }
        const MAX: usize = 4096;
        let before = self.query.len();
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

    pub(super) fn key(&mut self, key: Key) -> Option<Choice> {
        // Settings are local and their rows never change asynchronously.
        if self.kind == MenuKind::Settings
            && (matches!(key, Key::Enter | Key::Left | Key::Right) || key == Key::Char(' '))
        {
            return self.picker.selected().map(|row| row.id.clone());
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
                Key::Ctrl('u') => self.query.clear(),
                Key::Ctrl('w') => {
                    let text = self.query.trim_end();
                    let n = text
                        .rsplit_once(char::is_whitespace)
                        .map_or(0, |(head, _)| head.trim_end().len());
                    self.query.truncate(n);
                }
                _ => return self.picker.key(key),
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
