use std::collections::HashSet;

use super::{Action, Choice, Key, Menu, MenuKind, PickerRow, TuiApp};
use crate::TuiHost;

pub(super) struct Draft {
    before: Vec<String>,
    patterns: Option<Vec<String>>,
    all: Vec<PickerRow<String>>,
    enabled: Vec<PickerRow<String>>,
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

    pub(in crate::app) fn scoped_models(&mut self, host: &impl TuiHost) -> Result<(), String> {
        let before = host.saved_models()?;
        let patterns = self.cycling(host, &before).to_vec();
        let catalog = host.models()?;
        let all = host.cycle_order(catalog.rows, &[]);
        let enabled = host.cycle_order(all.clone(), &patterns);
        let draft = Draft {
            before,
            patterns: Some(patterns),
            all,
            enabled,
        };
        self.open_menu(MenuKind::Scoped, draft.rows(), None);
        if let Some(menu) = &mut self.menu {
            menu.scope = Some(draft);
            menu.models.windows = catalog.windows;
        }
        Ok(())
    }
}

impl Draft {
    fn rows(&self) -> Vec<PickerRow<Choice>> {
        let mut seen = HashSet::new();
        let mut n = 0;
        let indent = 6 + self.enabled.len().to_string().len();
        let mut rows = Vec::new();
        for (enabled, routes) in [(true, &self.enabled), (false, &self.all)] {
            for row in routes {
                if !seen.insert(&row.id) {
                    continue;
                }
                let mark = if enabled && row.available {
                    n += 1;
                    format!("[x] {n}.")
                } else if enabled {
                    "[x]".into()
                } else {
                    "[ ]".into()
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

    fn edit(&mut self, id: &str, key: Key) {
        let pos = self.enabled.iter().position(|r| r.id == id);
        match (key, pos) {
            (Key::Char(' '), Some(_)) => self.enabled.retain(|r| r.id != id),
            (Key::Char(' '), None) => {
                let Some(row) = self.all.iter().find(|r| r.id == id) else {
                    return;
                };
                self.enabled.push(row.clone());
            }
            (Key::Char('['), Some(i)) if i > 0 => self.enabled.swap(i, i - 1),
            (Key::Char(']'), Some(i)) if i + 1 < self.enabled.len() => self.enabled.swap(i, i + 1),
            _ => return,
        }
        // A route-level edit pins the expanded order; merely opening and saving retains globs.
        self.patterns = None;
    }
}

impl Menu {
    pub(super) fn scope_key(&mut self, key: Key) -> Option<Action> {
        let draft = self.scope.as_mut()?;
        let selected = self.picker.selected().map(|r| r.id.clone());
        match key {
            Key::Enter | Key::Ctrl('s') => {
                if draft.enabled.is_empty() && draft.patterns.is_none() {
                    self.warning = Some("Choose a model or Ctrl+R for all".into());
                    return None;
                }
                let models = draft
                    .patterns
                    .take()
                    .unwrap_or_else(|| draft.enabled.iter().map(|r| r.id.clone()).collect());
                return Some(Action::ApplyModels {
                    before: (key == Key::Ctrl('s')).then(|| std::mem::take(&mut draft.before)),
                    models,
                });
            }
            Key::Ctrl('r') => {
                draft.patterns = Some(Vec::new());
                draft.enabled.clone_from(&draft.all);
                self.query.clear();
            }
            Key::Char(' ' | '[' | ']') => {
                if let Some(Choice::Model(id)) = &selected {
                    draft.edit(id, key);
                }
            }
            _ => {
                self.key(key);
                return None;
            }
        }
        self.warning = None;
        self.all_rows = draft.rows();
        self.filter(selected);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Host;

    impl TuiHost for Host {
        fn models(&self) -> Result<crate::ModelCatalog, String> {
            Ok(["local/a", "local/b", "local/c"]
                .map(|id| PickerRow {
                    id: id.into(),
                    label: id.into(),
                    available: true,
                })
                .to_vec()
                .into())
        }
    }

    #[test]
    fn filtering_preserves_selection_and_edits_the_global_order() {
        let mut app = TuiApp::new(80, 24);
        app.scoped_models(&Host).unwrap();
        app.menu.as_mut().unwrap().paste("LOCAL/B");
        app.menu_key(Key::Char(' '));
        assert_eq!(
            app.menu
                .as_ref()
                .unwrap()
                .picker
                .selected()
                .unwrap()
                .label
                .trim(),
            "[ ]"
        );
        app.menu_key(Key::Char(' '));
        app.menu_key(Key::Char('['));
        app.menu_key(Key::Char('['));
        app.menu_key(Key::Enter);
        assert_eq!(
            app.actions.pop_front(),
            Some(Action::ApplyModels {
                before: None,
                models: vec!["local/b".into(), "local/a".into(), "local/c".into()],
            })
        );
    }

    #[test]
    fn cancel_discards_edits_and_reset_saves_an_open_scope() {
        let mut app = TuiApp::new(80, 24);
        app.model_scope = Some(vec!["local/c".into()]);
        app.scoped_models(&Host).unwrap();
        app.menu_key(Key::Char(' '));
        app.menu_key(Key::Enter);
        assert!(app.menu.as_ref().unwrap().warning.is_some());
        app.menu_key(Key::Escape);
        assert!(app.actions.is_empty());
        assert_eq!(app.cycling(&Host, &[]), ["local/c"]);
        app.scoped_models(&Host).unwrap();
        app.menu_key(Key::Ctrl('r'));
        app.menu_key(Key::Ctrl('s'));
        assert_eq!(
            app.actions.pop_front(),
            Some(Action::ApplyModels {
                before: Some(vec![]),
                models: vec![]
            })
        );
    }
}
