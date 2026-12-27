mod discovery;
use super::optional;
use std::{
    collections::VecDeque,
    io::{self, Write},
    time::{Duration, Instant},
};

use ion_agent::{CancellationToken, Notice, RuntimeError, Session};

use super::switch;
use super::tty::{self, Shutdown, Terminal};
use super::{
    actions::{compact_status, host_action, save_prefs},
    artifacts, auth, editor, replay,
};
use crate::app::{commands::MenuKind, session::Snapshot, skill, turns::ManualCompact};
use crate::{Action, ShadowDiff, Task, TuiApp, TuiError, TuiHost, app::host::tasks::Waits};

mod commands;
use commands::execute;

impl TuiApp {
    pub(super) async fn refresh_workspace_notice(
        &mut self,
        host: &impl TuiHost,
        session: &Session,
    ) {
        self.workspace_notice = host
            .workspace_notice(session)
            .await
            .unwrap_or_else(|err| Some(format!("Could not read session workspace: {err}")));
    }
}

pub(super) struct View<'a, H> {
    pub session: &'a Session,
    pub host: &'a H,
    pub parked: &'a [Task<H>],
    pub waits: &'a mut Waits,
}

pub(super) async fn drive<W: Write, H: TuiHost>(
    view: View<'_, H>,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    signal: &mut Shutdown,
    events: &mut VecDeque<crate::TermEvent>,
) -> Result<Option<(switch::Next<H>, Action)>, TuiError> {
    let View {
        session,
        host,
        parked,
        waits,
    } = view;
    let quit = || {
        host.on_quit(session);
        for task in parked {
            task.host.on_quit(&task.session);
        }
    };
    let mut changes = host.inbox().map(ion_agent::DecisionInbox::subscribe);
    app.refresh_inbox(host.inbox());
    app.refresh_workspace_notice(host, session).await;
    // Detached read-only snapshot for full-content transcript Find; never
    // takes the writer lease, so it cannot block close or handoff.
    app.history = session
        .history()
        .ok()
        .and_then(crate::app::history::Reader::start);
    let (mut observer, status) = session.observe_with_status().await?;
    app.session = Snapshot::read(session, host).await?;
    app.recall_through = Some(status.rev);
    if let Err(err) = app.sync_input_history(host).await {
        app.status = Some(err.into());
    }
    app.update_complete();
    app.auto_compact_locked = host.auto_compact_locked();
    app.attach_tools(session, host);
    if let Some(s) = &app.session.settings {
        app.auto_compact = s.auto_compact;
        // Recovering an operator only records the lost outcome; it needs no model.
        if status.passive()
            && !status.operator()
            && !s.model_available
            && app.startup_notice.is_none()
        {
            app.startup_notice = Some(format!(
                "Paused turn requires {}/{}; run /login to recover or /new",
                s.model.provider.0, s.model.model.0
            ));
        }
        if let Some(m) = &s.compaction_model
            && !s.compaction_available
        {
            let msg = format!(
                "Compaction model {}/{} unavailable; run /login",
                m.provider.0, m.model.0
            );
            let notice = app.startup_notice.get_or_insert_with(String::new);
            if !notice.is_empty() {
                notice.push_str(" · ");
            }
            notice.push_str(&msg);
        }
        app.usage
            .set_price(s.model.clone(), app.session.meta.pricing);
    }
    // A physical turn can settle before its task joins. Keep the original
    // run receipt through detach, even if the new snapshot already looks idle.
    use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
    let mut task = match &waits.run {
        Some(run) => Some(run.wait().boxed()),
        None => status
            .running_turn()
            .map(|turn| session.wait_task(turn).boxed()),
    };
    if waits.compact.is_some() {
        app.manual_compact = if waits.cancelling {
            ManualCompact::Cancelling
        } else {
            ManualCompact::InFlight
        };
    }
    let mut replay = Some(Box::pin(replay::read(
        session,
        replay::Snapshot::new(app, status),
        app.transcript.rev(),
    )));
    let mut command: Option<(CancellationToken, _)> = None;
    let mut readers = artifacts::Jobs::default();
    let mut discovery = discovery::Jobs::default();
    let mut task_updates = FuturesUnordered::new();
    let mut skills = skill::Jobs::default();
    // A startup picker has no underlying conversation to fall back to.
    let picking = app.sessions_scope().is_some();
    let mut branch = None;
    let mut review_typeahead = false;
    let mut quota = crate::app::footer::QuotaRefresh::default();
    app.viewport.artifacts.enable();
    loop {
        let now = Instant::now();
        if quota.changed(&app.session) {
            app.scheduler.immediate();
        }
        if !tty.read(now, events)? {
            // No terminal remains to authorize new input or observe a reply.
            // Return custody to the session owner; the CLI stops and joins.
            return Ok(None);
        }
        app.poll_input_history();
        let before = app.ui_prefs();
        let opening = app.menu.is_none();
        let sending = command.is_some()
            && app
                .menu
                .as_ref()
                .is_some_and(|m| m.kind == MenuKind::ControlInput);
        let confirming = !sending && !review_typeahead && app.pump_input(events, out)?;
        if !confirming {
            app.refresh_agents(session);
            if !task_updates.is_empty() && !app.tasks_open() {
                task_updates.clear();
            }
        }
        if opening || !confirming {
            app.refresh_commands(session, opening, task.is_none());
        }
        if picking && app.menu.is_none() && !matches!(app.actions.front(), Some(Action::Switch(_)))
        {
            clear_dock(app, out, false).await?;
            return Ok(None);
        }
        if matches!(app.actions.front(), Some(Action::Interrupt)) {
            session.cancel_follow_ups();
            if let Some((cancel, _)) = &command {
                cancel.cancel();
            }
        }
        if app.manual_compact == ManualCompact::Cancelling
            && let Some(job) = &waits.compact
        {
            waits.cancelling = true;
            job.cancel();
        }
        if let Some(msg) = app.startup_notice.take() {
            app.status = Some(msg);
        }
        // Ctrl+D is an idle exit. Only /quit or double Ctrl+C explicitly
        // authorize abandoning a parked draft or stopping background work.
        if app.actions.front() == Some(&Action::ExitIfIdle) {
            app.actions.pop_front();
            if app.parked.values().any(|v| v.composer.has_draft())
                || parked.iter().any(|task| {
                    task.waits
                        .run
                        .as_ref()
                        .is_some_and(|run| run.wait().now_or_never().is_none())
                        || task
                            .waits
                            .compact
                            .as_ref()
                            .is_some_and(|job| job.wait().now_or_never().is_none())
                        || !task.session.commands().is_empty()
                })
            {
                app.status = Some("Other tasks open · Ctrl+N to switch · /quit to stop all".into());
                app.scheduler.immediate();
            } else {
                app.actions.push_front(Action::Exit);
            }
        }
        let exiting = app.actions.front() == Some(&Action::Exit);
        let save = app
            .actions
            .iter()
            .position(|a| matches!(a, Action::SaveUiPrefs(_)));
        if let Some(i) = save
            && let Some(Action::SaveUiPrefs(prefs)) = app.actions.remove(i)
            && let Err(err) = save_prefs(session, host, app, before, prefs).await
        {
            let msg = format!("Could not save settings: {err}");
            if exiting {
                quit();
                clear_dock(app, out, false).await?;
                return Err(io::Error::other(msg).into());
            }
            app.status = Some(msg);
        }
        if exiting {
            quit();
            // Release the mutable tail before removing the composer. This is a
            // final presentation only: don't persist a visibility change.
            if app.inline() && app.next_item < app.transcript.items().len() {
                app.recent.releasing = true;
                app.thinking = false;
                let deadline = Instant::now() + Duration::from_millis(50);
                while app.next_item < app.transcript.items().len() && Instant::now() < deadline {
                    let before = app.next_item;
                    app.scheduler.immediate();
                    app.render_with_cursor(Instant::now(), out, || tty.recover_cursor())?;
                    if app.next_item == before && out.remaining_rows() != 0 {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    } else {
                        tokio::task::yield_now().await;
                    }
                }
            }
            clear_dock(app, out, false).await?;
            return Ok(None);
        }
        let mut drained = events.is_empty();
        #[cfg(unix)]
        {
            drained &= !tty.input_pending();
        }
        // Physical settlement can precede a continuation, summary, or stop hook.
        // Keep control and steering responsive while the actor joins the task.
        if command.is_none()
            && let Some(action) = app.dispatch(task.is_none())
        {
            // Host actions may await while newer keystrokes accumulate.
            drained = false;
            match action {
                Action::StopJob(id) => {
                    app.status = Some(
                        if session.request_command_stop(id) {
                            "Command stop requested · /commands to collect"
                        } else {
                            "Command is no longer running"
                        }
                        .into(),
                    );
                    app.scheduler.immediate();
                }
                Action::Agents => app.show_agents(session),
                Action::SteerAgent { .. }
                | Action::StopAgent(_)
                | Action::Submit { .. }
                | Action::Interact { .. }
                | Action::Shell(_)
                | Action::Interrupt
                | Action::Resume => {
                    app.scheduler.immediate();
                    let cancel = CancellationToken::new();
                    let result = execute(session, host, action, cancel.clone());
                    command = Some((cancel, result));
                }
                Action::AttachImage => app.attach_image().await,
                Action::SendImage => {
                    command = Some((
                        CancellationToken::new(),
                        app.send_image(session).boxed_local(),
                    ));
                    app.scheduler.immediate();
                }
                Action::Compact(instructions) => {
                    app.scheduler.immediate();
                    match session.start_compact(instructions).await {
                        Ok(job) => {
                            app.status = None;
                            waits.compact = Some(job);
                        }
                        Err(err) => finish_compaction(app, Err(err)),
                    }
                }
                #[cfg(unix)]
                Action::Suspend => {
                    suspend(app, tty, out).await?;
                    // Only stop Ion, not a parent shell sharing our process group.
                    let stopped = signal_hook::low_level::raise(signal_hook::consts::SIGTSTP);
                    resume(app, tty, out)?;
                    stopped?;
                    app.scheduler.immediate();
                }
                Action::EditDraft => match editor::edit(app, tty, out, signal).await {
                    Err(TuiError::Io(err)) if tty::disconnected(&err) => return Ok(None),
                    result => result?,
                },
                Action::Providers(preferred) => app.providers(host, preferred),
                Action::AddProvider => {
                    if !auth::can_prompt(session, app, "adding a provider").await? {
                        continue;
                    }
                    suspend(app, tty, out).await?;
                    let result = tokio::select! {
                        result = host.add_provider() => result,
                        res = signal.recv(false) => return Err(TuiError::Signal(res?)),
                    };
                    resume(app, tty, out)?;
                    match result {
                        Ok(id) => app.provider_added(host, id),
                        Err(err) => app.status = Some(err),
                    }
                }
                // The store is shared, but this action only rebinds the attached
                // model and summarizer. Refuse before prompting or writing.
                Action::ShowLogin
                | Action::ShowLogout
                | Action::Login { .. }
                | Action::Logout(_)
                    if !parked.is_empty() =>
                {
                    app.status =
                        Some("Multiple tasks open · quit Ion before changing credentials".into());
                    app.scheduler.immediate();
                }
                Action::ShowLogin => auth::menu(app, host, false),
                Action::ShowLogout => auth::menu(app, host, true),
                Action::Login { provider, browse } => {
                    auth::login(session, app, tty, out, host, (&provider, browse), signal).await?;
                }
                Action::Logout(id) => {
                    auth::logout(session, host, app, &id).await?;
                }
                Action::Tasks => task_updates = app.show_tasks(parked),
                Action::New
                | Action::Attach(_)
                | Action::Switch(_)
                | Action::Tree(_)
                | Action::Fork(_)
                | Action::CloneSession => {
                    app.scheduler.immediate();
                    app.status = None;
                    match switch::select(session, host, parked, &action).await {
                        Ok(Some(next)) => return Ok(Some((next, action))),
                        Ok(None) => {}
                        Err(mut err) => {
                            err.push_str(app.restore_queue_suffix());
                            app.status = Some(err);
                            review_typeahead = true;
                        }
                    }
                    if picking {
                        let warning = app.status.take();
                        app.start_sessions();
                        if let Some(menu) = &mut app.menu {
                            menu.warning = warning;
                        }
                    }
                }
                action => host_action(session, host, app, action).await,
            }
            app.update_complete();
        }
        if review_typeahead {
            switch::review(app, events)?;
        }
        skills.sync(app, drained, host);
        discovery.sync(app, host, session);
        if branch.is_none()
            && std::mem::take(&mut app.session.refresh)
            && let Some(s) = &app.session.settings
        {
            let cwd = s.cwd.clone();
            branch = Some(tokio::task::spawn_blocking(move || {
                crate::app::session::branch(&cwd)
            }));
        }
        // Sample input before publishing the refusal, not after: a user
        // responding to the visible frame can already have pressed Enter.
        let burst_drained = review_typeahead && events.is_empty() && !tty.has_typeahead()?;
        if let Some(menu) = app.pending_review()
            && tty.has_typeahead()?
        {
            menu.picker.clear_selection();
        }
        match app.render_with_cursor(now, out, || tty.recover_cursor()) {
            Ok(_) => {}
            Err(TuiError::Io(err)) if tty::disconnected(&err) => return Ok(None),
            Err(err) => return Err(err),
        }

        // Don't rearm shortcuts until the failure frame and the entire
        // input burst (including a split bracketed paste) have drained.
        if burst_drained && !out.has_pending_output() {
            review_typeahead = false;
        }
        readers.sync(app, session);
        // Unix input and actor events wake the loop directly. A quiet view
        // only needs a fallback for changes such as terminal geometry. Keep
        // the fast tick for Windows console input and unfinished frames.
        let tick = if cfg!(unix)
            && drained
            && !app.busy()
            && app.actions.is_empty()
            && app.log.is_none()
            && app.search.is_none()
            && !app.scheduler.has_pending_frame()
            && !out.has_pending_output()
        {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(8)
        };
        #[cfg(unix)]
        let input = tty.ready();
        #[cfg(windows)]
        let input = std::future::pending::<io::Result<()>>();
        tokio::select! {
            // Buffered edits wait for the admission receipt. A full input batch
            // leaves the descriptor readable, so don't spin on readiness.
            ready = input, if (!sending && !app.holds_draft()) || events.is_empty() => ready?,
            res = signal.recv(false) => return Err(TuiError::Signal(res?)),
            result = optional(branch.as_mut()) => {
                branch = None;
                if !app.session.refresh {
                    app.session.set_branch(result.ok().flatten());
                    app.scheduler.immediate();
                }
            }
            page = optional(replay.as_mut()) => {
                let next = replay::apply(app, page?, host);
                replay = next.map(|snapshot| {
                    Box::pin(replay::read(session, snapshot, app.transcript.rev()))
                });
            }
            // A lag snapshot must not resolve an admission whose receipt is still pending.
            notice = observer.recv(), if replay.is_none() && !app.pending.in_flight() => {
                let Some(notice) = notice else { return Err(RuntimeError::Closed.into()) };
                let lagged = matches!(notice, Notice::Lagged { .. });
                if lagged || matches!(notice, Notice::TurnSettled { .. }) {
                    app.session.refresh = true;
                }
                app.observe(notice, host)?;
                if lagged {
                    let (next, status) = session.observe_with_status().await?;
                    observer = next;
                    if let Some(s) = &mut app.session.settings {
                        s.context_tokens = session.settings().await?.context_tokens;
                    }
                    replay = Some(Box::pin(replay::read(session, replay::Snapshot::new(app, status), app.transcript.rev())));
                }
            }
            (action, res) = optional(command.as_mut().map(|(_, result)| result)) => {
                command = None;
                if let Some(run) = commands::resolve(session, app, action, res).await? {
                    task = Some(run.wait().boxed());
                    waits.run = Some(run);
                }
                app.update_complete();
            }
            end = optional(task.as_mut()), if app.active.is_none() && command.is_none() => {
                task = None;
                waits.run = None;
                commands::joined(app, end)?;
            }
            out = optional(waits.compact.as_ref().map(|job| job.wait())) => {
                waits.compact = None;
                waits.cancelling = false;
                finish_compaction(app, out);
            }
            loaded = skills.wait() => {
                if let Some((id, rows)) = loaded {
                    app.skills_loaded(id, rows);
                }
            }
            // Keep a local navigation + confirmation pair on the same snapshot.
            result = discovery.wait(app, host, session, picking), if !confirming => result?,
            Some(row) = task_updates.next(), if !confirming && !task_updates.is_empty() => app.refresh_task(row),
            _ = optional(changes.as_mut().map(|rx| rx.changed())), if !confirming => app.refresh_inbox(host.inbox()),
            loaded = readers.wait() => loaded.apply(app),
            _ = tokio::time::sleep_until((now + tick).into()) => {}
        }
    }
}

fn finish_compaction(app: &mut TuiApp, out: Result<ion_agent::CompactOutcome, RuntimeError>) {
    let state = std::mem::take(&mut app.manual_compact);
    // Cancellation can lose the race with commit. Report the real outcome,
    // but never treat a late success as permission to send queued prompts.
    let restore = state == ManualCompact::Cancelling
        || matches!(out, Err(_) | Ok(ion_agent::CompactOutcome::Cancelled));
    let mut status = compact_status(out);
    if restore {
        status.push_str(app.restore_queue_suffix());
    }
    app.status = Some(status);
    app.scheduler.immediate();
}

pub(super) async fn suspend<W: Write>(
    app: &mut TuiApp,
    tty: &Terminal,
    out: &mut ShadowDiff<W>,
) -> Result<(), TuiError> {
    clear_dock(app, out, true).await?;
    app.finish_row(out);
    Ok(tty.suspend()?)
}

pub(super) fn resume<W: Write>(
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
) -> Result<(), TuiError> {
    out.set_inline_origin(tty.resume()?);
    let (w, h) = tty.size();
    app.resize(w, h);
    Ok(())
}

async fn clear_dock<W: Write>(
    app: &TuiApp,
    out: &mut ShadowDiff<W>,
    editor: bool,
) -> Result<(), TuiError> {
    async fn drain<W: Write>(out: &mut ShadowDiff<W>) -> io::Result<()> {
        while out.drain()? == crate::WriteStatus::Accepted {
            out.begin_tick();
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        Ok(())
    }
    out.set_geometry(app.terminal_size);
    let flush = async {
        drain(out).await?;
        if editor {
            // The inline dock may be hidden underneath the alternate screen.
            out.leave_alt(None)?;
            drain(out).await?;
        }
        out.clear_inline()?;
        drain(out).await
    };
    match tokio::time::timeout(Duration::from_millis(100), flush).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) if tty::disconnected(&err) => Ok(()),
        Ok(Err(err)) => Err(err.into()),
        Err(err) => Err(io::Error::new(io::ErrorKind::TimedOut, err).into()),
    }
}

#[cfg(test)]
mod tests;
