use crate::app::DraftOwner;
use crate::{FrameScheduler, Key, Navigation, Task, TermEvent, TuiApp, TuiError, TuiHost};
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
    app.session.actions.push_back(crate::Action::Exit);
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

impl DraftOwner {
    pub(super) async fn capture(session: &Session) -> Result<Option<Self>, String> {
        let Some(binding) = session.history_binding() else {
            return Ok(None);
        };
        let saved = session
            .reopen_state()
            .await
            .map_err(|err| err.to_string())?;
        Ok(Some(Self {
            binding,
            rev: saved.head.rev,
            digest: saved.digest,
        }))
    }
}

impl TuiApp {
    pub(super) async fn switch_draft(
        &mut self,
        current: Option<DraftOwner>,
        next: &Session,
        keep_commands: bool,
    ) {
        self.save_switch_draft();
        let mut editor = std::mem::take(&mut self.ui.composer);
        if let Some(owner) = current {
            // A blank editor can still own cut text. Park it with the journal,
            // but reload persistent workspace recall from its own store.
            if editor.park_history(keep_commands) {
                self.ui.drafts.insert(owner, editor);
            }
            if let Some(status) = &mut self.ui.status {
                status.push_str(" in previous session");
            }
        }
        let Some(binding) = next.history_binding() else {
            return;
        };
        let mut candidates: Vec<_> = self
            .ui
            .drafts
            .keys()
            .filter(|owner| owner.binding == binding)
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }
        // A backup restored in place can share the path, inode and ID.
        // Keep divergent editors parked, including when verification fails.
        candidates.sort_unstable_by_key(|owner| std::cmp::Reverse(owner.rev));
        let matched = tokio::task::spawn_blocking(move || {
            let history = binding.open()?;
            for owner in candidates {
                if history.contains_prefix(owner.rev, owner.digest)? {
                    return Ok(Some(owner));
                }
            }
            Ok::<_, ion_session::JournalError>(None)
        })
        .await;
        let reason = match matched {
            Ok(Ok(Some(owner))) => {
                if let Some(draft) = self.ui.drafts.remove(&owner) {
                    self.ui.composer = draft;
                }
                return;
            }
            Ok(Ok(None)) => "History changed",
            _ => "Could not verify history",
        };
        let status = self.ui.status.get_or_insert_default();
        if !status.is_empty() {
            status.push_str(" · ");
        }
        status.push_str(reason);
        status.push_str(" · saved input kept with original history");
    }
}

pub(super) async fn select<H: TuiHost>(
    view: &super::local::View<'_, H>,
    app: &mut TuiApp,
    change: Navigation,
    startup: bool,
    discard: bool,
) -> Result<Option<Task<H>>, String> {
    let session = view.session;
    let host = view.host;
    if matches!(&change, Navigation::Open(Some(target)) if target.is_current(session)) {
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
    // Capture the source under its writer lease before opening the destination.
    let mut current = if startup {
        None
    } else {
        DraftOwner::capture(session).await?
    };
    let unsent = app.ui.composer.has_draft() || app.session.pending.len() != 0;
    if (unsent || app.ui.composer.has_cuts())
        && let Some(owner) = current.as_ref()
        && !host.lists_journal(owner.binding.clone()).await
    {
        if unsent {
            return Err(
                "Can't reopen via /resume · finish or clear the draft before switching".into(),
            );
        }
        // Cuts cannot follow the user into a different journal. Keep them
        // recoverable until the user agrees AND the destination opens.
        if !discard {
            app.confirm_discard("Discard cut text?", change);
            return Ok(None);
        }
        current = None;
    }
    let carry = matches!(&change, Navigation::Handoff(..)) && session.history_path().is_none();
    let (next, status, prompt) = match change {
        Navigation::Open(target) => (host.open(session, target.as_ref()).await?, None, None),
        Navigation::Handoff(target, excerpt) => {
            let next = host.handoff(session, &target, excerpt).await?;
            let status =
                super::actions::model_status(&target.id, target.options.fast.unwrap_or(false));
            (next, Some(status), None)
        }
        Navigation::Fork(target) => (
            host.fork(session, &target).await?,
            Some("Forked session — edit the restored prompt and submit".into()),
            Some(target.text),
        ),
        Navigation::CloneSession => (
            host.clone_session(session).await?,
            Some("Cloned session".into()),
            None,
        ),
        Navigation::Tree(target) => {
            let next = host.tree(session, &target).await?;
            let status = if !target.text.is_empty() {
                "Navigated session tree — edit the restored prompt and submit"
            } else if next.session.id() == &target.session {
                "Navigated to the branch tip"
            } else {
                "Navigated to an earlier revision"
            };
            (
                next,
                Some(status.into()),
                (!target.text.is_empty()).then_some(target.text),
            )
        }
    };

    // Only a successful open transfers the editor. It and the status survive
    // reset_session; the old attachment's queue, recall and menu do not.
    if carry {
        app.save_switch_draft();
    } else if !startup {
        app.switch_draft(current, &next.session, app.session.recall.is_none())
            .await;
    }
    if let Some(text) = prompt {
        app.restore_prompt(&text);
    }
    if status.is_some() {
        app.ui.status = status;
    }
    Ok(Some(next))
}
