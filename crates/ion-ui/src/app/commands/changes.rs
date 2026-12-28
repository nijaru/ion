use ion_session::{ItemId, ItemKind};

use super::{Choice, MenuScreen, PickerRow, TuiApp};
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
        let peer = self.session.snapshot.peer().is_some();
        let mut commands = self
            .session
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| super::bash_result(item).map(|label| (item.id, label)))
            .peekable();
        let mut after = None;
        let cwd = self
            .session
            .snapshot
            .settings
            .as_ref()
            .map(|s| s.cwd.as_path());
        let rows: Vec<_> = self
            .session
            .transcript
            .items()
            .iter()
            .rev()
            .filter_map(|item| {
                let ItemKind::Tool {
                    tool,
                    target,
                    status,
                    ..
                } = &item.kind
                else {
                    return None;
                };
                if matches!(
                    tool.as_str(),
                    "acp:edit" | "acp:write" | "acp:delete" | "acp:move"
                ) {
                    return Some(PickerRow {
                        id: Choice::Change(item.id),
                        label: format!(
                            "Agent-reported · {tool} {} ({status:?})",
                            target.as_deref().unwrap_or("")
                        ),
                        available: true,
                    });
                }
                // Keep each file searchable, even when the transcript elides the middle.
                let path = self
                    .session
                    .transcript
                    .change_paths(item.id)?
                    .iter()
                    .map(|path| ion_session::transcript::path_target(path, cwd))
                    .collect::<Vec<_>>()
                    .join(", ");
                while commands.peek().is_some_and(|(id, _)| *id > item.id) {
                    after = commands.next();
                }
                let mut label = format!("#{:<4} {tool}  {}", item.id.seq.0, path.escape_debug());
                if *status != ion_session::ToolStatus::Ok {
                    label.push_str(&format!(" · published before {status:?}"));
                }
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
            self.ui.status = Some(
                if peer {
                    "No agent-reported changes"
                } else {
                    "No published edits or writes recorded"
                }
                .into(),
            );
            return;
        }
        self.open_menu(MenuScreen::Changes, rows, None);
    }

    pub(in crate::app) fn open_change(&mut self, id: ItemId, revise: bool) {
        self.session.menu = None;
        if revise {
            let Some(paths) = self.session.transcript.change_paths(id) else {
                self.ui.status = Some("Agent-reported change · inspect before revising".into());
                return;
            };
            let path = paths
                .iter()
                .map(|p| format!("{p:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let prompt = format!(
                "Revise the change to {path} (result #{}). Check the current file and preserve unrelated edits. Requested revision: ",
                id.seq.0
            );
            if !self.ui.composer.suggest_prompt(prompt) {
                self.ui.status = Some("Finish editing the recalled prompt first".into());
                return;
            }
            self.dismiss_complete();
        } else {
            self.set_mode(Mode::Viewer);
            self.session.viewport.focus_item(id);
        }
    }
}
