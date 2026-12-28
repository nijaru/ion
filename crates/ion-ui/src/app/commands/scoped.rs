use crate::app::keys::*;
use std::collections::{HashMap, HashSet};

use super::{Action, Choice, Menu, MenuScreen, PickerRow, TuiApp};
use crate::TuiHost;
use crate::app::model_list::Models;

pub(in crate::app) struct ScopedBrowser {
    pub(super) draft: Draft,
    pub models: Models,
    pub(super) loading: bool,
}

#[derive(Clone, Copy)]
pub(super) enum ListEdit {
    Toggle,
    MoveUp,
    MoveDown,
}

#[derive(Clone, Copy)]
pub(super) enum ScopeEdit {
    Model(ListEdit),
    All,
    Clear,
    Provider,
}

pub(super) struct Draft {
    before: Vec<String>,
    groups: Vec<Group>,
    confirm: bool,
    // None is a cleared draft; an empty pattern list selects all, including new arrivals.
    patterns: Option<Vec<String>>,
    all: Vec<PickerRow<String>>,
    enabled: Vec<PickerRow<String>>,
}

struct Group {
    pattern: String,
    active: bool,
    ids: Vec<String>,
}

fn expand(host: &impl TuiHost, rows: &[PickerRow<String>], pattern: &String) -> Vec<String> {
    host.cycle_order(rows.to_vec(), std::slice::from_ref(pattern))
        .into_iter()
        .map(|r| r.id)
        .collect()
}

impl TuiApp {
    pub(in crate::app) fn cycling<'a>(
        &'a self,
        host: &'a impl TuiHost,
        saved: &'a [String],
    ) -> &'a [String] {
        if let Some(scope) = &self.session.model_scope {
            scope
        } else if host.cli_models().is_empty() {
            saved
        } else {
            host.cli_models()
        }
    }

    pub(in crate::app) async fn scope_saved(&mut self, host: &impl TuiHost, models: Vec<String>) {
        self.session.model_scope = Some(models.clone());
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        match &mut menu.screen {
            MenuScreen::Models(browser) => {
                // Follow the highlighted model across reordering without interrupting discovery.
                browser.navigated = true;
                browser.restore();
                let token = menu.token;
                self.load_models(token, host, None).await;
            }
            MenuScreen::Scoped(browser) => {
                browser.draft.groups.retain(|g| models.contains(&g.pattern));
                browser.draft.before = models;
            }
            _ => {}
        }
    }

    pub(in crate::app) async fn scoped_models(
        &mut self,
        host: &impl TuiHost,
    ) -> Result<(), String> {
        let catalog = host.models().await?;
        let before = catalog.saved;
        let patterns = self.cycling(host, &before).to_vec();
        let all = host.cycle_order(catalog.rows, &[]);
        let enabled = host.cycle_order(all.clone(), &patterns);
        let mut groups = Vec::new();
        let mut seen = HashSet::new();
        for pattern in patterns.iter().chain(&before) {
            if (pattern.contains('/') && !pattern.contains('*')) || !seen.insert(pattern) {
                continue;
            }
            groups.push(Group {
                pattern: pattern.clone(),
                active: patterns.contains(pattern),
                ids: expand(host, &all, pattern),
            });
        }
        let draft = Draft {
            groups,
            confirm: false,
            before,
            patterns: Some(patterns),
            all,
            enabled,
        };
        let selected = self
            .session
            .menu
            .as_ref()
            .filter(|menu| matches!(menu.screen, MenuScreen::Models(_)))
            .and_then(|menu| menu.picker.selected())
            .map(|row| row.id.clone());
        let rows = draft.rows();
        let mut models = Models::default();
        models.facts = catalog.facts;
        models.agents = catalog.agents;
        models.measure_rows(&rows);
        let browser = ScopedBrowser {
            draft,
            models,
            loading: true,
        };
        self.open_menu(MenuScreen::Scoped(browser), rows, selected);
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
        let patterns = self.patterns.as_ref()?;
        self.groups
            .iter()
            .find(|group| {
                self.before.contains(&group.pattern)
                    && !patterns.contains(&group.pattern)
                    && !patterns.is_empty()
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

    pub(super) fn heading(&self, title: String, width: u16, loading: bool) -> String {
        let n = self.enabled.iter().filter(|r| r.available).count();
        let state = if self.patterns.as_ref() != Some(&self.before) {
            " · session only"
        } else {
            ""
        };
        let full = format!("{title} · {n} enabled{state}");
        if full.chars().count() + 6 <= usize::from(width) {
            full
        } else {
            let progress = match (loading, state.is_empty()) {
                (true, true) => " · loading",
                (true, false) => " …",
                _ => "",
            };
            format!("{n} selected{state}{progress}")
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
    pub(in crate::app) fn favorite_list(&self, id: &str) -> Option<&Vec<String>> {
        let MenuScreen::Models(browser) = &self.screen else {
            return None;
        };
        browser.favorites.as_ref().filter(|_| !id.contains('*'))
    }

    pub(in crate::app) fn favorite_neighbor(&self, list: &[String], up: bool) -> Option<usize> {
        let (position, _) = self.picker.position()?;
        let rows = self.picker.rows();
        let index = |row: &PickerRow<Choice>| {
            let id = model(&row.id)?;
            list.iter().position(|m| m == id)
        };
        if up {
            rows[..position - 1].iter().rev().find_map(index)
        } else {
            rows[position..].iter().find_map(index)
        }
    }

    pub(super) fn favorite(&mut self, edit: ListEdit, id: &str) -> Option<Action> {
        let Some(before) = self.favorite_list(id) else {
            self.warning = Some(format!(
                "Use {} to edit overrides or patterns",
                label(EDIT_LIST)
            ));
            return None;
        };
        let selected = before.iter().position(|m| m == id);
        let mut models = before.clone();
        match edit {
            ListEdit::Toggle if selected.is_some() => models.retain(|m| m != id),
            ListEdit::Toggle => models.push(id.to_owned()),
            ListEdit::MoveUp | ListEdit::MoveDown => {
                // Swap visible neighbors without displacing hidden or offline IDs.
                let up = matches!(edit, ListEdit::MoveUp);
                models.swap(selected?, self.favorite_neighbor(before, up)?);
            }
        }
        Some(Action::SaveModels {
            before: before.clone(),
            models,
        })
    }

    pub(super) fn refresh_scope(
        &mut self,
        host: &impl TuiHost,
        catalog: Result<crate::ModelCatalog, String>,
        result: Result<(), String>,
    ) {
        let MenuScreen::Scoped(browser) = &mut self.screen else {
            return;
        };
        browser.loading = false;
        let draft = &mut browser.draft;
        let catalog = match catalog {
            Ok(catalog) => catalog,
            Err(err) => {
                self.warning = Some(err);
                return;
            }
        };
        if self.warning.is_none() {
            self.warning = result.err();
        }
        browser.models.facts = catalog.facts;
        browser.models.agents = catalog.agents;
        let all = host.cycle_order(catalog.rows, &[]);
        if all == draft.all {
            browser.models.measure_rows(self.picker.rows());
            return;
        }
        let selected = self.picker.selected().map(|r| r.id.clone());
        if let Some(patterns) = &draft.patterns {
            draft.enabled = host.cycle_order(all.clone(), patterns);
        }
        for group in &mut draft.groups {
            group.ids = expand(host, &all, &group.pattern);
        }
        draft.all = all;
        draft.confirm = false;
        self.all_rows = draft.rows();
        self.filter(selected);
    }

    pub(in crate::app) fn cancel_scope_save(&mut self) -> bool {
        if let MenuScreen::Scoped(browser) = &mut self.screen
            && std::mem::take(&mut browser.draft.confirm)
        {
            self.warning = None;
            return true;
        }
        false
    }

    pub(super) fn save_scope(&mut self) -> Option<Action> {
        let MenuScreen::Scoped(browser) = &mut self.screen else {
            return None;
        };
        let draft = &mut browser.draft;
        let confirmed = std::mem::take(&mut draft.confirm);
        if draft.enabled.is_empty() {
            self.warning = Some(format!("Choose a model or {} for all", label(ALL)));
            return None;
        }
        if !confirmed && let Some(pattern) = draft.split_group() {
            self.warning = Some(format!("{} again: {pattern} → fixed IDs", label(SAVE)));
            draft.confirm = true;
            return None;
        }
        Some(Action::SaveModels {
            before: draft.before.clone(),
            models: draft.patterns.clone()?,
        })
    }

    pub(super) fn edit_scope(
        &mut self,
        edit: ScopeEdit,
        selected: Option<Choice>,
        scope: &mut Option<Vec<String>>,
    ) -> Option<()> {
        let MenuScreen::Scoped(browser) = &mut self.screen else {
            return None;
        };
        let draft = &mut browser.draft;
        let len = draft.enabled.len();
        let reset = matches!(edit, ScopeEdit::All) && self.query.is_empty();
        match edit {
            ScopeEdit::All if reset => {
                draft.enabled.clone_from(&draft.all);
                for group in &mut draft.groups {
                    group.active = false;
                }
            }
            ScopeEdit::All | ScopeEdit::Clear => {
                let ids = self
                    .picker
                    .rows()
                    .iter()
                    .filter_map(|row| model(&row.id))
                    .collect::<HashSet<_>>();
                if ids.is_empty() {
                    return None;
                }
                draft.toggle(&ids, Some(matches!(edit, ScopeEdit::All)));
            }
            ScopeEdit::Model(ListEdit::Toggle) => {
                draft.toggle(&HashSet::from([model(selected.as_ref()?)?]), None)
            }
            ScopeEdit::Provider => {
                let (provider, _) = model(selected.as_ref()?)?.split_once('/')?;
                let ids = self
                    .all_rows
                    .iter()
                    .filter_map(|r| model(&r.id))
                    .filter(|id| id.split_once('/').is_some_and(|(p, _)| p == provider))
                    .collect();
                draft.toggle(&ids, None);
            }
            ScopeEdit::Model(direction) => draft.move_model(
                model(selected.as_ref()?)?,
                matches!(direction, ListEdit::MoveUp),
            )?,
        }
        if !reset
            && len == draft.enabled.len()
            && !matches!(
                edit,
                ScopeEdit::Model(ListEdit::MoveUp | ListEdit::MoveDown)
            )
        {
            return None;
        }
        if draft.enabled.is_empty() {
            draft.patterns = None;
            self.warning = Some(format!(
                "Choose a model · {} keeps the previous list",
                label(BACK)
            ));
        } else {
            draft.patterns = Some(if reset {
                Vec::new()
            } else {
                draft.edited_patterns()
            });
            scope.clone_from(&draft.patterns);
        }
        self.all_rows = draft.rows();
        self.filter(selected);
        Some(())
    }
}
