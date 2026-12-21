use super::{Choice, MenuKind};
use crate::{Action, ForkTarget, PickerRow, TreeTarget, TuiApp};
use ion_session::ItemKind;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum Target {
    Fork(ForkTarget),
    Tree(TreeTarget),
}

impl Target {
    pub(super) fn select(self) -> Action {
        match self {
            Self::Fork(t) => Action::Fork(t),
            Self::Tree(t) => Action::Tree(t),
        }
    }
}

impl TuiApp {
    pub(in crate::app) fn fork_menu(&mut self) {
        if self.active.is_some() {
            self.status = Some("Stop the current turn before forking".into());
            return;
        }
        let rows: Vec<PickerRow<Choice>> = self
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| {
                let ItemKind::User(msg) = &item.kind else {
                    return None;
                };
                let text = msg.text();
                if text.is_empty() {
                    return None;
                }
                let label: String = text.lines().next().unwrap_or("").chars().take(80).collect();
                Some(PickerRow {
                    id: Choice::Navigate(Target::Fork(ForkTarget {
                        seq: item.id.seq,
                        text,
                    })),
                    label,
                    available: true,
                })
            })
            .collect();
        if rows.is_empty() {
            self.status = Some("No user messages to fork from".into());
            return;
        }
        let active = rows.first().map(|row| row.id.clone());
        self.open_menu(MenuKind::Fork, rows, active);
    }

    pub(super) fn start_tree(&mut self) {
        if self.active.is_some() {
            self.status = Some("Stop the current turn before navigating the tree".into());
            return;
        }
        self.status = None;
        self.open_menu(MenuKind::Tree, Vec::new(), None);
    }

    pub(in crate::app) fn tree_request(&self) -> Option<u64> {
        self.menu
            .as_ref()
            .filter(|m| m.kind == MenuKind::Tree && m.loading)
            .map(|m| m.token)
    }

    pub(in crate::app) fn tree_loaded(
        &mut self,
        token: u64,
        result: Result<Vec<PickerRow<TreeTarget>>, String>,
    ) {
        let Some(menu) = self
            .menu
            .as_mut()
            .filter(|m| m.kind == MenuKind::Tree && m.loading && m.token == token)
        else {
            return;
        };
        match result {
            Ok(rows) => {
                menu.all_rows = Choice::rows(rows, |t| Choice::Navigate(Target::Tree(t)));
                menu.loading = false;
                menu.filter(None);
            }
            Err(err) => {
                self.menu = None;
                self.status = Some(format!("Could not load the session tree: {err}"));
                self.update_complete();
            }
        }
        self.scheduler.immediate();
    }
}
