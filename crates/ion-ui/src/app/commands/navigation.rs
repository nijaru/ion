use super::{Choice, MenuScreen};
use crate::{Action, ForkTarget, PickerRow, TreeTarget, TuiApp};
use ion_session::ItemKind;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum Target {
    Fork(ForkTarget),
    Steer(ForkTarget),
    Tree(TreeTarget),
}

impl Target {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Fork(t) | Self::Steer(t) => &t.text,
            Self::Tree(t) => &t.text,
        }
    }

    pub(super) fn preview(&self, start: usize) -> String {
        let prefix = match self {
            Self::Fork(_) => String::new(),
            Self::Steer(_) => "Steer (before turn) · ".into(),
            Self::Tree(t) => format!("{} · ", t.session.short()),
        };
        super::prompts::preview(prefix, self.text().trim(), start)
    }

    pub(in crate::app) fn enter_label(&self) -> &'static str {
        match self {
            Self::Fork(_) | Self::Steer(_) => "fork and edit",
            Self::Tree(t) if t.text.is_empty() => "open",
            Self::Tree(_) => "open and edit",
        }
    }

    pub(super) fn select(self) -> Action {
        match self {
            Self::Fork(t) | Self::Steer(t) => Action::Fork(t),
            Self::Tree(t) => Action::Tree(t),
        }
    }
}

impl TuiApp {
    pub(in crate::app) fn fork_menu(&mut self) {
        if self.busy() {
            self.ui.status = Some("Stop the current turn before forking".into());
            return;
        }
        let rows: Vec<PickerRow<Choice>> = self
            .session
            .transcript
            .items()
            .iter()
            .filter_map(|item| {
                // A steer can be displayed with a later result. Fork before its
                // admission, never after the turn that flushed it to the UI.
                let id = match &item.kind {
                    ItemKind::User(msg) => Target::Fork(ForkTarget {
                        seq: item.id.seq,
                        text: msg.text(),
                    }),
                    ItemKind::Steer(msg) => Target::Steer(ForkTarget {
                        seq: ion_session::Seq(item.id.sub),
                        text: msg.text(),
                    }),
                    _ => return None,
                };
                if id.text().trim().is_empty() {
                    return None;
                }
                let label = id.preview(0);
                Some(PickerRow {
                    id: Choice::Navigate(id.into()),
                    label,
                    available: true,
                })
            })
            .collect();
        if rows.is_empty() {
            self.ui.status = Some("No user messages to fork from".into());
            return;
        }
        self.open_menu(MenuScreen::Fork, rows, None);
    }

    pub(super) fn start_tree(&mut self) {
        if self.busy() {
            self.ui.status = Some("Stop the current turn before navigating the tree".into());
            return;
        }
        self.ui.status = None;
        self.open_menu(MenuScreen::Tree { loading: true }, Vec::new(), None);
    }

    pub(in crate::app) fn tree_request(&self) -> Option<u64> {
        self.session
            .menu
            .as_ref()
            .filter(|m| matches!(m.screen, MenuScreen::Tree { loading: true }))
            .map(|m| m.token)
    }

    pub(in crate::app) fn tree_loaded(
        &mut self,
        token: u64,
        result: Result<Vec<PickerRow<TreeTarget>>, String>,
    ) {
        if self.tree_request() != Some(token) {
            return;
        }
        let Some(menu) = &mut self.session.menu else {
            return;
        };
        match result {
            Ok(rows) => {
                menu.all_rows = Choice::rows(rows, |t| Choice::Navigate(Target::Tree(t).into()));
                menu.screen = MenuScreen::Tree { loading: false };
                menu.filter(None);
            }
            Err(err) => {
                self.session.menu = None;
                self.session.warning = Some(format!("Could not load the session tree: {err}"));
                self.update_complete();
            }
        }
        self.session.scheduler.immediate();
    }
}
