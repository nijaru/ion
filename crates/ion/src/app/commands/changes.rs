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
        // Bracket each change by journal result order. A command may have
        // started earlier or be unrelated; its status is not a verdict on the edit.
        let mut commands = self
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| super::bash_result(item).map(|label| (item.id, label)))
            .peekable();
        let mut after = None;
        let rows: Vec<_> = self
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| {
                let ItemKind::Tool { tool, target, .. } = &item.kind else {
                    return None;
                };
                let paths = self.transcript.change_paths(item.id.seq)?;
                let mut path = target.as_deref().unwrap_or("(unnamed)").to_owned();
                for extra in &paths[1..] {
                    path.push_str(", ");
                    path.extend(extra.chars().take(160));
                    if extra.chars().nth(160).is_some() {
                        path.push('…');
                    }
                }
                while commands.peek().is_some_and(|(id, _)| *id > item.id) {
                    after = commands.next();
                }
                let mut label = format!("#{:<4} {tool}  {}", item.id.seq.0, path.escape_debug());
                match (commands.peek(), &after) {
                    (Some((_, prev)), Some((_, next))) => {
                        label.push_str(&format!("  ·  bash results: {prev} before · {next} after"));
                    }
                    (Some((_, prev)), None) => {
                        label.push_str(&format!("  ·  bash result: {prev} before"))
                    }
                    (None, Some((_, next))) => {
                        label.push_str(&format!("  ·  bash result: {next} after"))
                    }
                    (None, None) => {}
                }
                Some(PickerRow {
                    id: Choice::Change(item.id),
                    label,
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
        let Some(paths) = self.transcript.change_paths(id.seq) else {
            return;
        };
        if revise {
            let path = paths
                .iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let prompt = format!(
                "Revise the change to {path} (result #{}). Check the current file and preserve unrelated edits. Requested revision: ",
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
