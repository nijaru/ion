use super::{Choice, Token};
use crate::{
    PickerRow, TuiApp, TuiHost,
    app::{
        commands::{self, Choice as Item, models},
        model_list::Models,
    },
};

#[derive(Default)]
pub(super) struct Arguments {
    command: Option<&'static str>,
    rows: Vec<PickerRow<Item>>,
    pub matches: Vec<String>,
    pub moved: bool,
    pub models: Models,
}

impl Arguments {
    pub(super) fn filter(&mut self, command: &str, query: &str) -> Vec<Choice> {
        self.moved = false;
        self.matches.clear();
        if self.command != Some(command) {
            return Vec::new();
        }
        if command == "/model" {
            let resolved = models::resolve(&self.rows, query);
            let effort = resolved.effort;
            self.matches = models::ranked(&self.rows, resolved)
                .into_iter()
                .filter(|r| r.available)
                .filter_map(|r| match &r.id {
                    Item::Model(id) => {
                        let mut id = id.clone();
                        if let Some(level) = effort {
                            id.push(':');
                            id.push_str(level.label());
                        }
                        Some(id)
                    }
                    _ => None,
                })
                .collect();
            if effort.is_some() {
                // Tab writes plain text, where a literal ID wins over an effort
                // suffix. Keep the typed query for the picker instead of silently
                // promoting another model when the best match cannot round-trip.
                let literals: std::collections::HashSet<_> = self
                    .rows
                    .iter()
                    .filter_map(|r| match &r.id {
                        Item::Model(id) if id.contains(':') => Some(id.to_ascii_lowercase()),
                        _ => None,
                    })
                    .collect();
                let safe = |id: &String| {
                    literals.is_empty() || !literals.contains(&id.to_ascii_lowercase())
                };
                if self.matches.first().is_some_and(|id| !safe(id)) {
                    self.matches.clear();
                } else {
                    self.matches.retain(safe);
                }
            }
            self.models.measure(self.matches.iter().map(String::as_str));
        } else {
            let query = query.to_lowercase();
            self.matches.extend(
                self.rows
                    .iter()
                    .filter(|r| r.available && r.label.to_lowercase().contains(&query))
                    .map(|r| r.label.clone()),
            );
        }
        (0..self.matches.len()).map(Choice::Argument).collect()
    }
}

#[test]
fn effort_completions_never_resolve_to_a_literal_even_if_unavailable() {
    let rows = [("a/base", true), ("b/base", true), ("b/base:HIGH", false)]
        .map(|(id, available)| PickerRow {
            id: Item::Model(id.into()),
            label: id.into(),
            available,
        })
        .to_vec();
    let mut args = Arguments {
        command: Some("/model"),
        rows,
        ..Default::default()
    };
    args.filter("/model", "bas:high ");
    assert_eq!(args.matches, ["a/base:high"]);
    args.filter("/model", "b/bas:high");
    assert!(args.matches.is_empty());
    args.filter("/model", "b/bas:low");
    assert_eq!(args.matches, ["b/base:low"]);
}

impl super::Complete {
    pub(in crate::app) fn invalidate_thinking(&mut self) {
        if self.args.command == Some("/thinking") {
            self.args = Arguments::default();
            if matches!(self.token, Some(Token::Argument("/thinking", _))) {
                self.rebuild(None);
            }
        }
    }

    pub(in crate::app) fn needs_arguments(&self) -> bool {
        matches!(self.token, Some(Token::Argument(name, _)) if self.args.command != Some(name) && !self.dismissed)
    }
}

impl TuiApp {
    pub(in crate::app) fn needs_model_arguments(&self) -> bool {
        self.session.menu.is_none()
            && self.session.complete.needs_arguments()
            && matches!(
                self.session.complete.token,
                Some(Token::Argument("/model" | "/agent", _))
            )
    }

    pub(in crate::app) fn model_arguments(&mut self, result: Result<crate::ModelCatalog, String>) {
        if !self.needs_model_arguments() {
            return;
        }
        let mut catalog = result
            .map(|rows| self.model_routes(rows))
            .unwrap_or_default();
        if matches!(
            self.session.complete.token,
            Some(Token::Argument("/agent", _))
        ) {
            let rows = std::iter::once("ion".to_owned())
                .chain(catalog.agents)
                .map(|id| PickerRow {
                    id: Item::Agent(id.clone()),
                    label: id,
                    available: true,
                })
                .collect();
            self.set_arguments("/agent", rows, Models::default());
            return;
        }
        let default = catalog.default_model.take().map(Item::Model);
        let mut models = Models::default();
        models.agents = std::mem::take(&mut catalog.agents);
        let (mut rows, _) =
            models::catalog(catalog, self.current_model().as_ref(), default.as_ref());
        models.prioritize(&mut rows, self.session.snapshot.peer());
        self.set_arguments("/model", rows, models);
    }

    // Snapshot once per argument edit session, not per keystroke. Enter on
    // unmodified input still resolves the typed command against fresh state.
    pub(in crate::app) fn sync_arguments(&mut self, host: &impl TuiHost) {
        let Some(Token::Argument(command, _)) = self.session.complete.token else {
            self.session.complete.args = Arguments::default();
            return;
        };
        if self.session.complete.dismissed
            || self.session.menu.is_some()
            || self.session.complete.args.command == Some(command)
        {
            return;
        }
        let rows = match command {
            "/thinking" => self
                .session
                .snapshot
                .meta
                .thinking_choices()
                .map(|level| PickerRow {
                    label: commands::effort(level).into(),
                    id: Item::Thinking(level),
                    available: true,
                })
                .collect(),
            "/login" => Item::rows(host.login_providers(), Item::Login),
            "/logout" => Item::rows(host.logout_providers(), Item::Logout),
            _ => return,
        };
        self.set_arguments(command, rows, Models::default());
    }

    fn set_arguments(&mut self, command: &'static str, rows: Vec<PickerRow<Item>>, models: Models) {
        let mut args = Arguments {
            command: Some(command),
            rows,
            models,
            ..Default::default()
        };
        for row in &mut args.rows {
            if let Item::Login(id) | Item::Logout(id) = &row.id {
                row.label.clone_from(id);
            }
        }
        self.session.complete.args = args;
        self.session.complete.rebuild(None);
        self.session.scheduler.immediate();
    }
}
