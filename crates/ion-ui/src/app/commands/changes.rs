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
                let Some(paths) = self.session.transcript.change_paths(item.id) else {
                    return matches!(
                        tool.as_str(),
                        "acp:edit" | "acp:write" | "acp:delete" | "acp:move"
                    )
                    .then(|| PickerRow {
                        id: Choice::ReportedChange(item.id),
                        label: format!(
                            "Agent-reported · {tool} {} ({status:?})",
                            target.as_deref().unwrap_or("")
                        ),
                        available: true,
                    });
                };
                // Keep each file searchable, even when the transcript elides the middle.
                let path = paths
                    .iter()
                    .map(|path| ion_session::transcript::path_target(path, cwd))
                    .collect::<Vec<_>>()
                    .join(", ");
                while commands.peek().is_some_and(|(id, _)| *id > item.id) {
                    after = commands.next();
                }
                let mut label = format!("#{}  {tool}  {}", item.id.seq.0, path.escape_debug());
                if *status != ion_session::ToolStatus::Ok {
                    label.push_str(&format!(" · published before {status:?}"));
                }
                let context = match (commands.peek(), &after) {
                    (Some((_, prev)), Some((_, next))) => {
                        format!("Bash before: {prev} · after: {next}")
                    }
                    (Some((_, prev)), None) => format!("Bash before: {prev}"),
                    (None, Some((_, next))) => format!("Bash after: {next}"),
                    (None, None) => String::new(),
                };
                Some(PickerRow {
                    id: Choice::PublishedChange {
                        id: item.id,
                        before: commands.peek().map(|(id, _)| *id),
                        after: after.as_ref().map(|(id, _)| *id),
                        context,
                    },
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
        if revise {
            let Some(paths) = self.session.transcript.change_paths(id) else {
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
                self.action_failed("Finish editing the recalled prompt first".into());
                return;
            }
            self.session.menu = None;
            self.dismiss_complete();
        } else {
            self.session.menu = None;
            self.set_mode(Mode::Viewer);
            self.session.viewport.focus_item(id);
        }
    }
}

#[test]
fn revision_follows_the_selected_publication_not_an_agent_report() {
    use crate::{Key, ShadowDiff, app::keys::REVISE};
    use ion_session::{
        AgentUpdate, AttemptId, Entry, OccurrenceId, Record, Seq, ToolEvidence, ToolStatus, TurnId,
    };

    let mut app = TuiApp::new(80, 12);
    let turn = TurnId(1);
    let published = Entry::ToolResult {
        turn,
        occ: OccurrenceId {
            seq: Seq(0),
            idx: 0,
        },
        call_id: "local".into(),
        tool: "edit".into(),
        status: ToolStatus::Ok,
        model_view: String::new(),
        evidence: ToolEvidence::publication(vec!["file.rs".into()]),
        artifact: None,
        images: vec![],
        compact: None,
        scratch: None,
    };
    let reported = Entry::AgentProgress {
        turn,
        attempt: AttemptId(1),
        update: AgentUpdate::Tool {
            occ: None,
            id: "peer".into(),
            tool: "acp:edit".into(),
            execution: None,
            facts: None,
            status: Some(ToolStatus::Ok),
            output: String::new(),
        },
    };
    let bash = Entry::ToolResult {
        turn,
        occ: OccurrenceId {
            seq: Seq(0),
            idx: 1,
        },
        call_id: "check".into(),
        tool: "bash".into(),
        status: ToolStatus::Error,
        model_view: "failed check".into(),
        evidence: Default::default(),
        artifact: None,
        images: vec![],
        compact: None,
        scratch: None,
    };
    for (seq, entry) in [(Seq(1), published), (Seq(2), bash), (Seq(3), reported)] {
        app.committed(&Record { seq, entry }, false, &());
    }
    app.review_changes();
    let mut out = ShadowDiff::new(Vec::new());
    let mut paint = |app: &mut TuiApp| {
        app.render(std::time::Instant::now(), &mut out).unwrap();
        out.shadow()
            .unwrap()
            .cells()
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
    };
    let screen = paint(&mut app);
    assert!(
        screen.contains("Enter inspect")
            && !screen.contains("Ctrl+R revise")
            && !screen.contains("bash after"),
        "{screen}"
    );
    app.key(REVISE);
    assert!(app.session.menu.is_some() && app.ui.status.is_none());
    assert!(app.ui.composer.text().is_empty());
    app.step(crate::TermEvent::Key(Key::Down), None).unwrap();
    let screen = paint(&mut app);
    assert!(
        screen.contains("Ctrl+R revise")
            && screen.contains("→ bash after")
            && !screen.contains("← bash before"),
        "{screen}"
    );
    app.step(crate::TermEvent::Resize(42, 20), None).unwrap();
    let screen = paint(&mut app);
    let rows: Vec<String> = screen
        .chars()
        .collect::<Vec<_>>()
        .chunks(42)
        .map(|line| line.iter().collect())
        .collect();
    let selected = rows
        .iter()
        .position(|line| line.contains("›") && line.contains("file.rs"))
        .unwrap();
    assert!(!rows[selected].contains('…'), "{rows:?}");
    assert!(
        rows[selected + 1].contains("Bash after: #2 failed"),
        "{rows:?}"
    );
    app.step(crate::TermEvent::Resize(80, 12), None).unwrap();
    paint(&mut app);
    app.key(Key::Left);
    assert_eq!(app.mode(), Mode::Inline);
    app.key(Key::Right);
    assert_eq!(app.mode(), Mode::Viewer);
    assert!(paint(&mut app).contains("failed check"));
    app.key(Key::Escape);
    assert!(paint(&mut app).contains("→ bash after"));
    app.key(REVISE);
    assert!(app.session.menu.is_none());
    assert!(
        app.ui
            .composer
            .text()
            .contains("Revise the change to \"file.rs\"")
    );
}
