use crate::{Action, FrameScheduler, Key, Task, TermEvent, TuiApp, TuiError, TuiHost};
use ion_agent::Session;
use std::collections::VecDeque;

// The user typed for a destination we couldn't attach. Keep text editable,
// but never let a buffered confirmation authorize work in the old session.
pub(super) fn review(app: &mut TuiApp, events: &mut VecDeque<TermEvent>) -> Result<(), TuiError> {
    let status = app.ui.status.take();
    for event in events.drain(..events.len().min(FrameScheduler::INPUT_BATCH)) {
        if matches!(
            event,
            TermEvent::Resize(..)
                | TermEvent::Key(Key::Char(_))
                | TermEvent::Paste(_)
                | TermEvent::PasteAborted
                | TermEvent::PasteTooLarge
        ) {
            // Startup resume reopens its picker; don't edit the CLI prompt underneath.
            app.step(event, None)?;
        }
    }
    app.ui.status = status;
    Ok(())
}

#[test]
fn handoff_keeps_terminal_state_but_retires_the_old_conversation() {
    use crate::{Mode, app::inline::Start};
    use ion_session::{LiveTail, Seq, TurnId};

    let mut app = TuiApp::new(80, 24);
    app.set_mode(Mode::Fullscreen);
    app.ui.inline_start = Start::Transcript;
    app.ui.program_resume = ion_tui::screen::ProgramResume::new("a".repeat(32));
    let guard = (Key::Enter, std::time::Instant::now());
    app.ui.repeat_guard = Some(guard);
    app.ui.thinking = true;
    let prefs = app.ui_prefs();
    app.activate(TurnId(7));
    app.live(
        TurnId(7),
        Seq(0),
        LiveTail {
            text: "old reply".into(),
            ..Default::default()
        },
    );
    app.update_live(crate::Paint::Stream);
    app.session.replay_through = Seq(4);
    app.session.queued_confirmation = Some((Key::Enter, 1));
    app.session.actions.push_back(Action::Exit);
    app.session.warning = Some("old failure".into());
    app.ui.status = Some("Cloned session".into());

    app.reset_session();

    assert_eq!(app.mode(), Mode::Fullscreen);
    assert!(matches!(app.ui.inline_start, Start::LeadBlank));
    assert!(app.ui.program_resume.is_some());
    assert_eq!(app.ui.repeat_guard, Some(guard));
    assert_eq!(app.ui_prefs(), prefs);
    assert_eq!(app.ui.status.as_deref(), Some("Cloned session"));
    assert!(app.transcript().live().text.is_empty());
    assert_eq!(app.session.live_rows.len(), 0);
    assert_eq!(app.session.replay_through, Seq(0));
    assert!(!app.busy());
    assert!(app.session.queued_confirmation.is_none());
    assert!(app.session.warning.is_none());
    assert_eq!(app.next_action(), None);
}

#[test]
fn failed_switch_keeps_rejected_paste_protection() {
    for failure in [TermEvent::PasteTooLarge, TermEvent::PasteAborted] {
        let mut app = TuiApp::new(80, 24);
        app.ui.composer.insert("!!echo partial");
        review(&mut app, &mut VecDeque::from([failure])).unwrap();
        app.step(TermEvent::Key(Key::Enter), None).unwrap();
        assert_eq!(app.next_action(), None);
        assert_eq!(app.ui.composer.text(), "!!echo partial");
    }
}

impl TuiApp {
    pub(super) fn switch_draft(&mut self, current: &Session, next: &Session, keep_commands: bool) {
        self.save_switch_draft();
        let mut editor = std::mem::take(&mut self.ui.composer);
        if let Some(binding) = current.history_binding() {
            // Keep edits, undo and refused input, never the workspace recall list
            // when persistent input history is active. When persistence is off,
            // retain accepted command/template recall in memory for this session.
            editor.park_history(keep_commands);
            if editor.has_draft() || editor.history().next().is_some() {
                self.ui.drafts.insert(binding, editor);
            }
            if let Some(status) = &mut self.ui.status {
                status.push_str(" in previous session");
            }
        }
        if let Some(binding) = next.history_binding()
            && let Some(draft) = self.ui.drafts.remove(&binding)
        {
            self.ui.composer = draft;
        }
    }
}

pub(super) async fn select<H: TuiHost>(
    view: &super::local::View<'_, H>,
    app: &TuiApp,
    action: &Action,
) -> Result<Option<Task<H>>, String> {
    let session = view.session;
    let host = view.host;
    if matches!(action, Action::Switch(target) if target.is_current(session)) {
        return Ok(None);
    }
    // A turn record can settle before the run (including its workers)
    // joins. A yielded command can outlive both, until the result is collected.
    if app.session.task_pending || view.waits.compact.is_some() {
        return Err("Wait for work to finish or press Esc to stop before switching".into());
    }
    if !session.commands().is_empty() {
        return Err("Collect outstanding commands in /commands before switching".into());
    }
    if (app.ui.composer.has_draft() || app.session.pending.len() != 0)
        && let Some(binding) = session.history_binding()
        && !host.lists_journal(binding).await
    {
        return Err("Can't reopen via /resume · finish or clear the draft before switching".into());
    }
    let next = match action {
        Action::Switch(target) => host.open(session, Some(target)).await?,
        Action::New => host.open(session, None).await?,
        Action::Handoff(target, excerpt) => host.handoff(session, target, excerpt.clone()).await?,
        Action::Fork(target) => host.fork(session, target).await?,
        Action::CloneSession => host.clone_session(session).await?,
        Action::Tree(target) => host.tree(session, target).await?,
        _ => unreachable!("not a session switch"),
    };
    Ok(Some(next))
}
