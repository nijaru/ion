use crate::{Action, FrameScheduler, Key, Task, TermEvent, TuiApp, TuiError, TuiHost};
use ion_agent::Session;
use std::collections::VecDeque;

// The user typed for a destination we couldn't attach. Keep text editable,
// but never let a buffered confirmation authorize work in the old session.
pub(super) fn review(app: &mut TuiApp, events: &mut VecDeque<TermEvent>) -> Result<(), TuiError> {
    let status = app.status.take();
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
    app.status = status;
    Ok(())
}

#[test]
fn failed_switch_keeps_rejected_paste_protection() {
    for failure in [TermEvent::PasteTooLarge, TermEvent::PasteAborted] {
        let mut app = TuiApp::new(80, 24);
        app.composer.insert("!!echo partial");
        review(&mut app, &mut VecDeque::from([failure])).unwrap();
        app.step(TermEvent::Key(Key::Enter), None).unwrap();
        assert_eq!(app.next_action(), None);
        assert_eq!(app.composer.text(), "!!echo partial");
    }
}

impl TuiApp {
    pub(super) fn switch_draft(&mut self, current: &Session, next: &Session) {
        self.save_switch_draft();
        let mut editor = std::mem::take(&mut self.composer);
        if let Some(binding) = current.history_binding() {
            // Keep edits, undo and refused input, never the workspace recall list.
            // Session ID alone would let a copy of the journal inherit the draft.
            editor.park_history();
            if editor.has_draft() || editor.history().next().is_some() {
                self.drafts.insert(binding, editor);
            }
            if let Some(status) = &mut self.status {
                status.push_str(" in previous session");
            }
        }
        if let Some(binding) = next.history_binding()
            && let Some(draft) = self.drafts.remove(&binding)
        {
            self.composer = draft;
        }
    }
}

pub(super) async fn select<H: TuiHost>(
    session: &Session,
    host: &H,
    waiting: bool,
    unsent: bool,
    action: &Action,
) -> Result<Option<Task<H>>, String> {
    if matches!(action, Action::Switch(target) if target.is_current(session)) {
        return Ok(None);
    }
    // A turn record can settle before the run (including its workers)
    // joins. A yielded command can outlive both, until the result is collected.
    if waiting {
        return Err("Wait for work to finish or press Esc to stop before switching".into());
    }
    if !session.commands().is_empty() {
        return Err("Collect outstanding commands in /commands before switching".into());
    }
    if unsent
        && let Some(binding) = session.history_binding()
        && !host.lists_journal(binding).await
    {
        return Err(
            "This file isn't in /resume · finish or clear the draft before switching".into(),
        );
    }
    let next = match action {
        Action::Switch(target) => host.open(session, Some(target)).await?,
        Action::New => host.open(session, None).await?,
        Action::Fork(target) => host.fork(session, target).await?,
        Action::CloneSession => host.clone_session(session).await?,
        Action::Tree(target) => host.tree(session, target).await?,
        _ => return Ok(None),
    };
    Ok(Some(next))
}
