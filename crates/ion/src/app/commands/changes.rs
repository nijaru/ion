use ion_session::{ItemId, ItemKind};

use super::{Choice, MenuKind, PickerRow, TuiApp};
use crate::Mode;

impl TuiApp {
    pub(in crate::app) fn review_changes(&mut self) {
        if !self.history_ready() {
            return;
        }
        // Keep repeated edits distinct: each result owns its own captured diff.
        // Neither the current worktree nor a shell command proves authorship.
        let rows: Vec<_> = self
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| {
                let ItemKind::Tool { tool, target, .. } = &item.kind else {
                    return None;
                };
                self.transcript.change_path(item.id.seq)?;
                let path = target.as_deref().unwrap_or("(unnamed)");
                Some(PickerRow {
                    id: Choice::Change(item.id),
                    label: format!("#{:<4} {tool}  {}", item.id.seq.0, path.escape_debug()),
                    available: true,
                })
            })
            .collect();
        if rows.is_empty() {
            self.status = Some("No successful direct edits or writes recorded".into());
            return;
        }
        self.open_menu(MenuKind::Changes, rows, None);
    }

    pub(in crate::app) fn open_change(&mut self, id: ItemId, revise: bool) {
        self.menu = None;
        let Some(path) = self.transcript.change_path(id.seq) else {
            return;
        };
        if revise {
            let prompt = format!(
                "Revise the change to {path:?} (result #{}). Check the current file and preserve unrelated edits. Requested revision: ",
                id.seq.0
            );
            if !self.composer.suggest_prompt(prompt) {
                self.status = Some("Finish editing the recalled prompt first".into());
                return;
            }
            self.dismiss_complete();
        } else {
            self.set_mode(Mode::Viewer);
            self.viewport.focus_item(id);
        }
    }
}
