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
    actions::{HostOutcome, compact_status, host_action, save_prefs},
    artifacts, auth, editor, replay,
};
use crate::app::{commands::MenuScreen, session::Snapshot, skill, turns::ManualCompact};
use crate::{Action, ShadowDiff, Task, TuiApp, TuiError, TuiHost, app::host::task::Waits};

mod commands;
mod status;
use commands::execute;
use ion_tui::screen::ProgramStatus;

impl TuiApp {
    pub(super) async fn refresh_workspace_notice(
        &mut self,
        host: &impl TuiHost,
        session: &Session,
    ) {
        self.session.workspace_notice = host
            .workspace_notice(session)
            .await
            .unwrap_or_else(|err| Some(format!("Could not read session workspace: {err}")));
    }
}

pub(super) struct View<'a, H> {
    pub session: &'a Session,
    pub host: &'a H,
    pub waits: &'a mut Waits,
}

pub(super) async fn drive<W: Write, H: TuiHost>(
    view: View<'_, H>,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    signal: &mut Shutdown,
    events: &mut VecDeque<crate::TermEvent>,
) -> Result<Option<(Task<H>, Action)>, TuiError> {
    let result = interact(view, app, tty, out, signal, events).await;
    // A fatal error can bypass the next render. Preserve the original error
    // even if the terminal is no longer writable.
    let state = match &result {
        Err(TuiError::Runtime(_) | TuiError::History(_)) => ProgramStatus::Error,
        Err(TuiError::Signal(_)) => ProgramStatus::Idle,
        _ => return result,
    };
    let _ = tokio::time::timeout(Duration::from_millis(100), async {
        drain(out).await?;
        out.program_status("ion", state)?;
        drain(out).await
    })
    .await;
    result
}

async fn interact<W: Write, H: TuiHost>(
    view: View<'_, H>,
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
    signal: &mut Shutdown,
    events: &mut VecDeque<crate::TermEvent>,
) -> Result<Option<(Task<H>, Action)>, TuiError> {
    // Buffered input can hand the terminal to an editor before the first
    // render. Retire the previous attachment before processing any of it.
    if let Some(resume) = &mut app.ui.program_resume {
        flush_terminal(async {
            drain(out).await?;
            resume.set(None);
            resume.flush(out)?;
            drain(out).await
        })
        .await?;
    }
    let mut reporter = status::Reporter::new();
    reporter.report(out, ProgramStatus::Idle)?;
    let View {
        session,
        host,
        waits,
    } = view;
    let quit = || host.on_quit(session);
    let mut changes = host.inbox().map(ion_agent::DecisionInbox::subscribe);
    app.refresh_decision(host.inbox());
    app.refresh_workspace_notice(host, session).await;
    app.session.history = session
        .history_binding()
        .map(crate::app::history::Reader::new);
    let (mut observer, status) = session.observe_with_status().await?;
    app.session.snapshot = Snapshot::read(session, host).await?;
    // Verifying uniqueness may read the whole archive. Don't block input
    // or first paint on it.
    // This future belongs to this attachment and drops on switch or exit.
    let mut registration = app.ui.program_resume.as_ref().and_then(|_| {
        let cwd = app.session.snapshot.settings.as_ref()?.cwd.clone();
        Some(Box::pin(
            async move { host.program_resume(session, &cwd).await },
        ))
    });
    app.session.recall_through = Some(status.rev);
    if let Err(err) = app.sync_input_history(host).await {
        app.session.warning = Some(err.into());
    }
    app.update_complete();
    app.ui.auto_compact_locked = host.auto_compact_locked();
    app.attach_tools(session, host);
    if let Some(s) = &app.session.snapshot.settings {
        app.ui.auto_compact = s.auto_compact;
        // Recovering an operator only records the lost outcome; it needs no model.
        if status.passive()
            && !status.operator()
            && !s.model_available
            && app.session.startup_notice.is_none()
        {
            app.session.startup_notice = Some(format!(
                "Paused turn requires {}/{}; run /login to recover or /new",
                s.model.provider.0, s.model.model.0
            ));
        }
        if s.peer_id.is_none()
            && let Some(m) = &s.compaction_model
            && !s.compaction_available
        {
            let msg = format!(
                "Compaction model {}/{} unavailable; run /login",
                m.provider.0, m.model.0
            );
            let notice = app.session.startup_notice.get_or_insert_with(String::new);
            if !notice.is_empty() {
                notice.push_str(" · ");
            }
            notice.push_str(&msg);
        }
        app.session
            .usage
            .set_price(s.model.clone(), app.session.snapshot.meta.pricing);
    }
    use futures_util::FutureExt;
    let mut task = status
        .running_turn()
        .map(|turn| session.wait_task(turn).boxed());
    let mut replay = Some(Box::pin(replay::read(
        session,
        replay::Snapshot::new(app, status),
        app.session.transcript.rev(),
    )));
    let mut command: Option<(CancellationToken, _)> = None;
    let mut readers = artifacts::Jobs::default();
    let mut discovery = discovery::Jobs::default();
    let mut skills = skill::Jobs::default();
    // A startup picker has no underlying conversation to fall back to.
    let picking = app.sessions_scope().is_some();
    let mut branch = None;
    let mut review_typeahead = false;
    let mut quota = crate::app::footer::QuotaRefresh::default();
    app.session.viewport.artifacts.enable();
    loop {
        let now = Instant::now();
        if quota.changed(&app.session.snapshot) {
            app.session.scheduler.immediate();
        }
        if !tty.read(now, events)? {
            // No terminal remains to authorize new input or observe a reply.
            // Return custody to the session owner; the CLI stops and joins.
            return Ok(None);
        }
        // Sample the join barrier before input, not just before painting.
        app.session.task_pending = task.is_some();
        #[cfg(unix)]
        {
            let stalled = tty.stalled_paste(now);
            if app.session.stalled_paste != stalled {
                app.disarm();
                app.session.stalled_paste = stalled;
                app.session.scheduler.immediate();
            }
        }
        app.poll_input_history();
        let before = app.ui_prefs();
        let opening = app.session.menu.is_none();
        let sending = command.is_some()
            && app
                .session
                .menu
                .as_ref()
                .is_some_and(|m| matches!(m.screen, MenuScreen::ControlInput));
        let confirming = !sending && !review_typeahead && app.pump_input(events, out)?;
        app.sync_steering(session)?;
        if !confirming {
            let count = session.delegation_count();
            if app.session.activity.agents != count {
                app.session.activity.agents = count;
                app.session.scheduler.immediate();
            }
        }
        if opening || !confirming {
            app.refresh_commands(session, opening);
        }
        if picking
            && app.session.menu.is_none()
            && !matches!(app.session.actions.front(), Some(Action::Switch(_)))
        {
            clear_dock(app, out, false).await?;
            return Ok(None);
        }
        if matches!(app.session.actions.front(), Some(Action::Interrupt)) {
            session.cancel_follow_ups();
            if let Some((cancel, _)) = &command {
                cancel.cancel();
            }
        }
        if app.session.manual_compact == ManualCompact::Cancelling
            && let Some(job) = &waits.compact
        {
            job.cancel();
        }
        if let Some(msg) = app.session.startup_notice.take() {
            app.session.warning = Some(match app.session.warning.take() {
                Some(previous) => format!("{previous} · {msg}"),
                None => msg,
            });
        }
        let exiting = app.session.actions.front() == Some(&Action::Exit);
        let save = app
            .session
            .actions
            .iter()
            .position(|a| matches!(a, Action::SaveUiPrefs(_)));
        if let Some(i) = save
            && let Some(Action::SaveUiPrefs(prefs)) = app.session.actions.remove(i)
            && let Err(err) = save_prefs(session, host, app, before, prefs).await
        {
            let msg = format!("Could not save settings: {err}");
            if exiting {
                quit();
                clear_dock(app, out, false).await?;
                return Err(io::Error::other(msg).into());
            }
            app.action_failed(msg);
        }
        if exiting {
            quit();
            // Release the mutable tail before removing the composer. This is a
            // final presentation only: don't persist a visibility change.
            if app.inline() && app.session.next_item < app.session.transcript.items().len() {
                app.session.recent.releasing = true;
                app.ui.thinking = false;
                let deadline = Instant::now() + Duration::from_millis(50);
                while app.session.next_item < app.session.transcript.items().len()
                    && Instant::now() < deadline
                {
                    let before = app.session.next_item;
                    app.session.scheduler.immediate();
                    app.render_with_cursor(Instant::now(), out, || tty.recover_cursor())?;
                    if app.session.next_item == before && out.remaining_rows() != 0 {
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
            && let Some(action) = app.next_action()
        {
            // Host actions may await while newer keystrokes accumulate.
            drained = false;
            match action {
                Action::StopJob(id) => {
                    app.ui.status = Some(
                        if session.request_command_stop(id) {
                            "Command stop requested · /commands to collect"
                        } else {
                            "Command is no longer running"
                        }
                        .into(),
                    );
                    app.session.scheduler.immediate();
                }
                Action::Submit { .. }
                | Action::Interact { .. }
                | Action::Shell(_)
                | Action::Interrupt
                | Action::Resume => {
                    app.session.scheduler.immediate();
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
                    app.session.scheduler.immediate();
                }
                Action::Compact(instructions) => {
                    app.session.scheduler.immediate();
                    match session.start_compact(instructions).await {
                        Ok(job) => {
                            app.ui.status = None;
                            waits.compact = Some(job);
                        }
                        Err(err) => {
                            reporter.admission(Some(&err));
                            finish_compaction(app, Err(err));
                        }
                    }
                }
                #[cfg(unix)]
                Action::Suspend => {
                    suspend(app, tty, out).await?;
                    // Only stop Ion, not a parent shell sharing our process group.
                    let stopped = signal_hook::low_level::raise(signal_hook::consts::SIGTSTP);
                    resume(app, tty, out)?;
                    stopped?;
                    app.session.scheduler.immediate();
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
                        Err(err) => app.session.warning = Some(err),
                    }
                }
                Action::ShowLogin => auth::menu(app, host, false),
                Action::ShowLogout => auth::menu(app, host, true),
                Action::Login { provider, browse } => {
                    auth::login(session, app, tty, out, host, (&provider, browse), signal).await?;
                }
                Action::Logout(id) => {
                    auth::logout(session, host, app, &id).await?;
                }
                Action::New
                | Action::Handoff(..)
                | Action::Switch(_)
                | Action::Tree(_)
                | Action::Fork(_)
                | Action::CloneSession => {
                    app.session.scheduler.immediate();
                    app.ui.status = None;
                    match switch::select(
                        session,
                        host,
                        app.session.task_pending || waits.compact.is_some(),
                        app.ui.composer.has_draft() || app.session.pending.len() != 0,
                        &action,
                    )
                    .await
                    {
                        Ok(Some(next)) => return Ok(Some((next, action))),
                        Ok(None) => {}
                        Err(mut err) => {
                            err.push_str(app.restore_queue_suffix());
                            app.session.warning = Some(err);
                            review_typeahead = true;
                        }
                    }
                    if picking {
                        let warning = app.session.warning.take();
                        app.start_sessions();
                        if let Some(menu) = &mut app.session.menu {
                            menu.warning = warning;
                        }
                    }
                }
                action => {
                    if host_action(session, host, app, action).await == HostOutcome::TargetRejected
                    {
                        review_typeahead = true;
                    }
                }
            }
            app.update_complete();
        }
        if review_typeahead {
            switch::review(app, events)?;
        }
        skills.sync(app, drained, host);
        discovery.sync(app, host, session);
        if branch.is_none()
            && std::mem::take(&mut app.session.snapshot.refresh)
            && let Some(s) = &app.session.snapshot.settings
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
        reporter.sync(
            out,
            app.phase().working(),
            app.session.decision.as_ref().map(|request| request.kind()),
        )?;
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
            && app.session.actions.is_empty()
            && app.session.log.is_none()
            && app.session.search.is_none()
            && !app.session.scheduler.has_pending_frame()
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
            command = optional(registration.as_mut()) => {
                registration = None;
                if let Some(resume) = &mut app.ui.program_resume {
                    resume.set(command);
                }
            }
            result = optional(branch.as_mut()) => {
                branch = None;
                if !app.session.snapshot.refresh {
                    app.session.snapshot.set_branch(result.ok().flatten());
                    app.session.scheduler.immediate();
                }
            }
            page = optional(replay.as_mut()) => {
                let next = replay::apply(app, page?, host);
                replay = next.map(|snapshot| {
                    Box::pin(replay::read(session, snapshot, app.session.transcript.rev()))
                });
            }
            // A lag snapshot must not resolve an admission whose receipt is still pending.
            notice = observer.recv(), if replay.is_none() && !app.session.pending.in_flight() => {
                let Some(notice) = notice else { return Err(RuntimeError::Closed.into()) };
                let lagged = matches!(notice, Notice::Lagged { .. });
                if lagged || matches!(notice, Notice::TurnSettled { .. }) {
                    app.session.snapshot.refresh = true;
                }
                app.observe(notice, host)?;
                if lagged {
                    let (next, status) = session.observe_with_status().await?;
                    observer = next;
                    if let Some(s) = &mut app.session.snapshot.settings {
                        s.context_tokens = session.settings().await?.context_tokens;
                    }
                    replay = Some(Box::pin(replay::read(session, replay::Snapshot::new(app, status), app.session.transcript.rev())));
                }
            }
            (action, res) = optional(command.as_mut().map(|(_, result)| result)) => {
                command = None;
                if action.admits() {
                    reporter.admission(res.as_ref().err());
                }
                if let Some(run) = commands::resolve(session, app, action, res).await? {
                    task = Some(run.wait().boxed());
                    waits.run = Some(run);
                }
                app.update_complete();
            }
            end = optional(task.as_mut()), if app.session.active.is_none() && command.is_none() => {
                task = None;
                waits.run = None;
                reporter.joined(end.as_ref().map(|summary| &summary.outcome));
                let failure = end.as_ref().ok().and_then(|summary| summary.agent_error);
                commands::joined(app, end)?;
                if let Some(reason) = failure {
                    app.agent_failure(session, reason).await;
                }
                if let Some(settings) = &app.session.snapshot.settings
                    && let Some(meta) = host.live_model_meta(&settings.model)
                {
                    app.set_model_meta(meta);
                }
            }
            out = optional(waits.compact.as_ref().map(|job| job.wait())) => {
                waits.compact = None;
                reporter.compacted(&out);
                finish_compaction(app, out);
            }
            loaded = skills.wait() => {
                if let Some((id, rows)) = loaded {
                    app.skills_loaded(id, rows);
                }
            }
            // Keep a local navigation + confirmation pair on the same snapshot.
            result = discovery.wait(app, host, session, picking), if !confirming => result?,
            _ = optional(changes.as_mut().map(|rx| rx.changed())), if !confirming => app.refresh_decision(host.inbox()),
            loaded = readers.wait() => loaded.apply(app),
            _ = tokio::time::sleep_until((now + tick).into()) => {}
        }
    }
}

fn finish_compaction(app: &mut TuiApp, out: Result<ion_agent::CompactOutcome, RuntimeError>) {
    let state = std::mem::take(&mut app.session.manual_compact);
    // Cancellation can lose the race with commit. Report the real outcome,
    // but never treat a late success as permission to send queued prompts.
    let restore = state == ManualCompact::Cancelling
        || matches!(out, Err(_) | Ok(ion_agent::CompactOutcome::Cancelled));
    let failed = out.is_err();
    let mut status = compact_status(out);
    if restore {
        status.push_str(app.restore_queue_suffix());
    }
    if failed {
        app.session.warning = Some(status);
    } else {
        app.ui.status = Some(status);
    }
    app.session.scheduler.immediate();
}

pub(super) async fn suspend<W: Write>(
    app: &mut TuiApp,
    tty: &Terminal,
    out: &mut ShadowDiff<W>,
) -> Result<(), TuiError> {
    clear_dock(app, out, true).await?;
    app.finish_publication(out);
    Ok(tty.suspend()?)
}

pub(super) fn resume<W: Write>(
    app: &mut TuiApp,
    tty: &mut Terminal,
    out: &mut ShadowDiff<W>,
) -> Result<(), TuiError> {
    out.set_inline_origin(tty.resume()?);
    if let Some(resume) = &mut app.ui.program_resume {
        resume.report_again();
    }
    let (w, h) = tty.size();
    app.resize(w, h);
    Ok(())
}

async fn drain<W: Write>(out: &mut ShadowDiff<W>) -> io::Result<()> {
    while out.drain()? == crate::WriteStatus::Accepted {
        out.begin_tick();
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    Ok(())
}

async fn clear_dock<W: Write>(
    app: &mut TuiApp,
    out: &mut ShadowDiff<W>,
    editor: bool,
) -> Result<(), TuiError> {
    out.set_geometry(app.ui.terminal_size);
    let flush = async {
        drain(out).await?;
        if editor {
            // The inline dock may be hidden underneath the alternate screen.
            out.leave_alt(None)?;
        } else {
            if let Some(resume) = &mut app.ui.program_resume {
                // Clear on explicit exit, never EOF, SIGHUP or SIGTERM.
                resume.set(None);
                resume.flush(out)?;
                drain(out).await?;
            }
            out.program_status("ion", ProgramStatus::Clear)?;
        }
        drain(out).await?;
        out.clear_inline()?;
        drain(out).await
    };
    flush_terminal(flush).await
}

async fn flush_terminal(flush: impl Future<Output = io::Result<()>>) -> Result<(), TuiError> {
    match tokio::time::timeout(Duration::from_millis(100), flush).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) if tty::disconnected(&err) => Ok(()),
        Ok(Err(err)) => Err(err.into()),
        Err(err) => Err(io::Error::new(io::ErrorKind::TimedOut, err).into()),
    }
}

#[cfg(test)]
mod tests;
