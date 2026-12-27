use crate::{
    Action, Anchor, FrameScheduler, Key, Mode, Task, Tasks, TermEvent, TuiApp, TuiError, TuiHost,
    app::Parked,
};
use ion_agent::{CloseMode, Session};
use std::{collections::VecDeque, io};

// The user typed for a destination we couldn't attach. Keep text editable,
// but never let a buffered confirmation authorize work in the old task.
pub(super) fn review(app: &mut TuiApp, events: &mut VecDeque<TermEvent>) -> Result<(), TuiError> {
    let status = app.status.take();
    for event in events.drain(..events.len().min(FrameScheduler::INPUT_BATCH)) {
        if matches!(
            event,
            TermEvent::Resize(..) | TermEvent::Key(Key::Char(_)) | TermEvent::Paste(_)
        ) {
            // Startup resume reopens its picker; don't edit the CLI prompt underneath.
            app.step(event, None)?;
        }
    }
    app.status = status;
    Ok(())
}

pub(super) enum Next<H> {
    Open(Task<H>),
    Parked(usize),
}

impl TuiApp {
    fn park_task(&mut self) -> Parked {
        let label = self.task_label();
        let mut composer = std::mem::take(&mut self.composer);
        composer.park_history();
        // Only committed items have stable identities across replay. A live
        // row could point into a different turn by the time we come back.
        let anchor = self
            .viewport
            .anchor()
            .filter(|a| self.mode == Mode::Fullscreen && matches!(a, Anchor::Item { .. }));
        Parked {
            composer,
            label,
            anchor,
        }
    }
}

impl<H: TuiHost> Tasks<H> {
    pub(super) async fn attach(
        &mut self,
        next: Next<H>,
        app: &mut TuiApp,
        startup: bool,
    ) -> Result<Option<Anchor>, TuiError> {
        let task = match next {
            Next::Open(task) => task,
            Next::Parked(index) => self.parked.remove(index),
        };
        let previous = std::mem::replace(&mut self.current, task);
        if startup {
            // -r uses an empty memory session solely to drive the picker.
            // Its command-line prompt belongs to the first real attachment.
            previous
                .close(CloseMode::StopAndJoin)
                .await
                .map_err(io::Error::other)?;
        } else {
            let id = previous.id;
            self.parked.push(previous);
            // A receipt, fold, undo stack or recalled command must never
            // migrate to a backup sharing a journal ID, or to another cwd.
            let parked = app.park_task();
            app.parked.insert(id, parked);
            if let Some(view) = app.parked.remove(&self.current.id) {
                app.composer = view.composer;
                if app.mode == Mode::Fullscreen {
                    return Ok(view.anchor);
                }
            }
        }
        Ok(None)
    }
}

#[test]
fn parking_ignores_provisional_rows_and_native_scrollback() {
    let mut app = TuiApp::new(80, 24);
    app.set_mode(Mode::Fullscreen);
    app.viewport.scroll_items(&[], 50, 20, -10);
    assert!(matches!(
        app.viewport.anchor(),
        Some(Anchor::LiveTail { .. })
    ));
    assert_eq!(app.park_task().anchor, None);

    app.viewport.focus_item(ion_session::ItemId {
        seq: ion_session::Seq(1),
        sub: 0,
    });
    app.set_mode(Mode::Inline);
    assert_eq!(app.park_task().anchor, None);
}

// Recheck a parked owner before giving up the current attachment. A closed
// actor or a replaced journal must not take the rest of the terminal down.
async fn check(session: &Session, listed: Option<&crate::SessionTarget>) -> Result<(), String> {
    session
        .status_detail()
        .await
        .map_err(|err| err.to_string())?;
    let Some(binding) = session.history_binding() else {
        return Ok(());
    };
    let header = tokio::task::spawn_blocking(move || binding.open()?.header())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    // A live owner can advance while the picker is visible. Check the
    // bound file (including inode), not just the displayed session ID.
    if let Some(target) = listed
        && (header.rev < target.rev || header.workspace != target.workspace)
    {
        return Err("Session changed since listing; list sessions again".into());
    }
    Ok(())
}

pub(super) async fn select<H: TuiHost>(
    session: &Session,
    host: &H,
    parked: &[Task<H>],
    action: &Action,
) -> Result<Option<Next<H>>, String> {
    let task = match action {
        Action::Attach(id) => {
            let index = parked
                .iter()
                .position(|task| task.id == *id)
                .ok_or("Task is no longer open")?;
            check(&parked[index].session, None).await?;
            return Ok(Some(Next::Parked(index)));
        }
        Action::Switch(target) => {
            if target.is_current(session) {
                return Ok(None);
            }
            if let Some(index) = parked
                .iter()
                .position(|task| target.is_current(&task.session))
            {
                check(&parked[index].session, Some(target)).await?;
                return Ok(Some(Next::Parked(index)));
            }
            host.open(session, Some(target)).await?
        }
        Action::New => host.open(session, None).await?,
        Action::Fork(target) => host.fork(session, target).await?,
        Action::CloneSession => host.clone_session(session).await?,
        Action::Tree(target) => {
            // An editable prompt always forks. Only a still-exact branch tip
            // can reuse an owner; a tip that advanced now needs a prefix fork.
            if target.text.is_empty()
                && let Some((index, task)) = parked.iter().enumerate().find(|(_, task)| {
                    task.session.id() == &target.session
                        && task.session.history_path() == Some(&target.journal)
                })
            {
                let binding = task
                    .session
                    .history_binding()
                    .ok_or("Missing journal binding")?;
                let through = target.through;
                let (rev, cut) = tokio::task::spawn_blocking(move || {
                    let history = binding.open()?;
                    Ok::<_, ion_session::JournalError>((history.rev()?, history.fork_cut(through)?))
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
                if cut.digest != target.sig {
                    return Err("Tree point changed; list sessions again".into());
                }
                if rev == through {
                    task.session
                        .status_detail()
                        .await
                        .map_err(|err| err.to_string())?;
                    return Ok(Some(Next::Parked(index)));
                }
            }
            host.tree(session, target).await?
        }
        _ => return Ok(None),
    };
    Ok(Some(Next::Open(task)))
}
