use std::collections::{HashMap, HashSet};

use super::{Action, Choice, Key, Menu, MenuKind, PickerRow, TuiApp};
use crate::TuiHost;

pub(super) struct Draft {
    before: Vec<String>,
    groups: Vec<Group>,
    confirm: bool,
    patterns: Vec<String>,
    all: Vec<PickerRow<String>>,
    enabled: Vec<PickerRow<String>>,
}

struct Group {
    pattern: String,
    active: bool,
    ids: Vec<String>,
}

impl TuiApp {
    pub(in crate::app) fn cycling<'a>(
        &'a self,
        host: &'a impl TuiHost,
        saved: &'a [String],
    ) -> &'a [String] {
        if let Some(scope) = &self.model_scope {
            scope
        } else if host.cli_models().is_empty() {
            saved
        } else {
            host.cli_models()
        }
    }

    pub(in crate::app) fn scope_saved(&mut self, models: Vec<String>) {
        if let Some(draft) = self.menu.as_mut().and_then(|m| m.scope.as_mut()) {
            draft.groups.retain(|g| models.contains(&g.pattern));
            draft.before = models;
        }
    }

    pub(in crate::app) fn scoped_models(&mut self, host: &impl TuiHost) -> Result<(), String> {
        let before = host.saved_models()?;
        let patterns = self.cycling(host, &before).to_vec();
        let catalog = host.models()?;
        let all = host.cycle_order(catalog.rows, &[]);
        let enabled = host.cycle_order(all.clone(), &patterns);
        let mut groups = Vec::new();
        let mut seen = HashSet::new();
        for pattern in patterns.iter().chain(&before) {
            if (pattern.contains('/') && !pattern.contains('*')) || !seen.insert(pattern) {
                continue;
            }
            let rows = host.cycle_order(all.clone(), std::slice::from_ref(pattern));
            groups.push(Group {
                pattern: pattern.clone(),
                active: patterns.contains(pattern),
                ids: rows.into_iter().map(|r| r.id).collect(),
            });
        }
        let draft = Draft {
            groups,
            confirm: false,
            before,
            patterns,
            all,
            enabled,
        };
        self.open_menu(MenuKind::Scoped, draft.rows(), None);
        if let Some(menu) = &mut self.menu {
            menu.scope = Some(draft);
            menu.models.facts = catalog.facts;
        }
        Ok(())
    }
}

impl Draft {
    fn edited_patterns(&self) -> Vec<String> {
        let positions: HashMap<_, _> = self
            .enabled
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.as_str(), i))
            .collect();
        let mut ends = vec![Vec::new(); self.enabled.len()];
        for group in &self.groups {
            if !group.active || group.ids.is_empty() {
                continue;
            }
            if let Some(last) = group.ids.iter().try_fold(0, |last, id| {
                positions.get(id.as_str()).map(|&i| i.max(last))
            }) {
                ends[last].push(group);
            }
        }
        // First match wins. A moved route can precede its group, but the
        // wildcard must never pull a later route ahead of the user's order.
        let mut out = Vec::new();
        let mut literals = 0;
        for (row, groups) in self.enabled.iter().zip(ends) {
            out.push(row.id.clone());
            literals += 1;
            for group in groups {
                // The trailing members still in group order need no explicit IDs.
                let mut members = group.ids.iter().rev();
                let n = out
                    .iter()
                    .rev()
                    .take(literals)
                    .take_while(|id| members.any(|m| m == *id))
                    .count();
                out.truncate(out.len() - n);
                out.push(group.pattern.clone());
                literals = 0;
            }
        }
        out
    }

    fn split_group(&self) -> Option<&str> {
        self.groups
            .iter()
            .find(|group| {
                self.before.contains(&group.pattern)
                    && !self.patterns.contains(&group.pattern)
                    && !self.patterns.is_empty()
                    && self.enabled.iter().any(|r| group.ids.contains(&r.id))
            })
            .map(|g| g.pattern.as_str())
    }

    fn rows(&self) -> Vec<PickerRow<Choice>> {
        let mut seen = HashSet::new();
        let mut n = 0;
        let indent = 4 + self.enabled.len().to_string().len();
        let mut rows = Vec::new();
        for (enabled, routes) in [(true, &self.enabled), (false, &self.all)] {
            for row in routes {
                if !seen.insert(&row.id) {
                    continue;
                }
                let mark = if enabled && row.available {
                    n += 1;
                    format!("✓ {n}.")
                } else if enabled {
                    "✓".into()
                } else {
                    String::new()
                };

                rows.push(PickerRow {
                    id: Choice::Model(row.id.clone()),
                    label: format!("{mark:<indent$}"),
                    available: row.available,
                });
            }
        }
        rows
    }

    pub(super) fn heading(&self, title: String, width: u16) -> String {
        let n = self.enabled.iter().filter(|r| r.available).count();
        let state = if self.enabled.is_empty() || self.patterns != self.before {
            " · session only"
        } else {
            ""
        };
        let full = format!("{title} · {n} enabled{state}");
        if full.chars().count() + 6 <= usize::from(width) {
            full
        } else {
            format!("{n} selected{state}")
        }
    }

    fn move_model(&mut self, id: &str, up: bool) -> Option<()> {
        let i = self.enabled.iter().position(|r| r.id == id)?;
        let j = if up { i.checked_sub(1)? } else { i + 1 };
        if j >= self.enabled.len() {
            return None;
        }
        self.enabled.swap(i, j);
        Some(())
    }

    fn toggle(&mut self, ids: &HashSet<&str>, enable: Option<bool>) {
        let selected: HashSet<_> = self.enabled.iter().map(|r| r.id.as_str()).collect();
        if enable.unwrap_or_else(|| !ids.is_subset(&selected)) {
            let add: Vec<_> = self
                .all
                .iter()
                .filter(|r| ids.contains(r.id.as_str()) && !selected.contains(r.id.as_str()))
                .cloned()
                .collect();
            self.enabled.extend(add);
        } else {
            self.enabled.retain(|r| !ids.contains(r.id.as_str()));
        }
    }
}

fn model(choice: &Choice) -> Option<&str> {
    match choice {
        Choice::Model(id) => Some(id),
        _ => None,
    }
}

impl Menu {
    pub(super) fn scope_key(
        &mut self,
        key: Key,
        scope: &mut Option<Vec<String>>,
    ) -> Option<Action> {
        let draft = self.scope.as_mut()?;
        let selected = self.picker.selected().map(|row| row.id.clone());
        let confirmed = std::mem::take(&mut draft.confirm);
        let len = draft.enabled.len();
        let reset = key == Key::Ctrl('a') && self.query.is_empty();
        match key {
            Key::Ctrl('s') => {
                if draft.enabled.is_empty() {
                    self.warning = Some("Choose a model or Ctrl+A for all".into());
                    return None;
                }
                if !confirmed && let Some(pattern) = draft.split_group() {
                    self.warning = Some(format!("Ctrl+S again: {pattern} → fixed IDs"));
                    draft.confirm = true;
                    return None;
                }
                return Some(Action::SaveModels {
                    before: draft.before.clone(),
                    models: draft.patterns.clone(),
                });
            }
            Key::Ctrl('a') if reset => {
                draft.enabled.clone_from(&draft.all);
                for group in &mut draft.groups {
                    group.active = false;
                }
            }
            Key::Ctrl('a' | 'x') => {
                let ids = self
                    .picker
                    .rows()
                    .iter()
                    .filter_map(|row| model(&row.id))
                    .collect::<HashSet<_>>();
                if ids.is_empty() {
                    return None;
                }
                draft.toggle(&ids, Some(key == Key::Ctrl('a')));
            }
            Key::Enter => draft.toggle(&HashSet::from([model(selected.as_ref()?)?]), None),
            Key::Ctrl('p') => {
                let (provider, _) = model(selected.as_ref()?)?.split_once('/')?;
                let ids = self
                    .all_rows
                    .iter()
                    .filter_map(|r| model(&r.id))
                    .filter(|id| id.split_once('/').is_some_and(|(p, _)| p == provider))
                    .collect();
                draft.toggle(&ids, None);
            }
            Key::AltUp | Key::AltDown => {
                draft.move_model(model(selected.as_ref()?)?, key == Key::AltUp)?
            }
            _ => {
                self.key(key);
                return None;
            }
        }
        if !reset && len == draft.enabled.len() && !matches!(key, Key::AltUp | Key::AltDown) {
            return None;
        }
        draft.patterns = if reset {
            Vec::new()
        } else {
            draft.edited_patterns()
        };
        if draft.enabled.is_empty() {
            self.warning = Some("Choose a model · Esc keeps the previous list".into());
        } else {
            *scope = Some(draft.patterns.clone());
        }
        self.all_rows = draft.rows();
        self.filter(selected);
        None
    }
}
