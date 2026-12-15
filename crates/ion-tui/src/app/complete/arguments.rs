use super::{Choice, Token};
use crate::{
    PickerRow, TuiApp, TuiHost,
    app::commands::{self, Choice as Item, models},
};

#[derive(Default)]
pub(super) struct Arguments {
    command: Option<&'static str>,
    rows: Vec<PickerRow<Item>>,
    pub matches: Vec<String>,
    pub moved: bool,
    pub models: super::super::model_list::Models,
}

impl Arguments {
    pub(super) fn filter(&mut self, command: &str, query: &str) -> Vec<Choice> {
        self.moved = false;
        self.matches.clear();
        if self.command != Some(command) {
            return Vec::new();
        }
        if command == "/model" {
            let effort = models::resolve(&self.rows, query).effort;
            self.matches = models::rank_in(&self.rows, &self.rows, query)
                .into_iter()
                .filter(|r| r.available)
                .filter_map(|r| match r.id {
                    Item::Model(mut id) => {
                        if let Some(level) = effort {
                            id.push(':');
                            id.push_str(level.label());
                        }
                        Some(id)
                    }
                    _ => None,
                })
                .collect();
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

impl super::Complete {
    pub(in crate::app) fn needs_arguments(&self) -> bool {
        matches!(self.token, Some(Token::Argument(name, _)) if self.args.command != Some(name) && !self.dismissed)
    }
}

impl TuiApp {
    // Snapshot once per argument edit session, not per keystroke. Enter on
    // unmodified input still resolves the typed command against fresh state.
    pub(in crate::app) fn sync_arguments(&mut self, host: &impl TuiHost) {
        let Some(Token::Argument(command, _)) = self.complete.token else {
            self.complete.args = Arguments::default();
            return;
        };
        if self.complete.dismissed
            || self.menu.is_some()
            || self.complete.args.command == Some(command)
        {
            return;
        }
        let mut windows = Default::default();
        let rows = match command {
            "/thinking" => self
                .session
                .meta
                .levels()
                .map(|level| PickerRow {
                    label: commands::effort(level).into(),
                    id: Item::Thinking(level),
                    available: true,
                })
                .collect(),
            "/model" => {
                let catalog = self.model_routes(host).unwrap_or_default();
                windows = catalog.windows;
                models::catalog(
                    host,
                    catalog.rows,
                    self.current_model().as_ref(),
                    host.default_model().map(Item::Model).as_ref(),
                )
            }
            "/login" => Item::rows(host.login_providers(), Item::Login),
            "/logout" => Item::rows(host.logout_providers(), Item::Logout),
            _ => return,
        };
        let mut args = Arguments {
            command: Some(command),

            rows,
            ..Default::default()
        };
        args.models.windows = windows;
        for row in &mut args.rows {
            if let Item::Login(id) | Item::Logout(id) = &row.id {
                row.label.clone_from(id);
            }
        }
        self.complete.args = args;
        self.complete.rebuild(None);
        self.scheduler.immediate();
    }
}
