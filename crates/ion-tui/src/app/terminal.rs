#[cfg(unix)]
mod tty;

#[cfg(windows)]
#[path = "terminal/windows.rs"]
mod tty;
#[cfg(windows)]
pub use tty::{ConsoleInput, ConsoleOutput};

#[cfg(any(unix, windows))]
mod replay;

#[cfg(any(unix, windows))]
mod actions;

#[cfg(any(unix, windows))]
mod sessions;

#[cfg(any(unix, windows))]
mod artifacts;

#[cfg(any(unix, windows))]
mod auth;

#[cfg(any(unix, windows))]
mod editor;

#[derive(Default)]
pub struct TerminalStart {
    pub prompt: Option<String>,
    pub notice: Option<String>,
    pub hold_prompt: bool,
    pub pick_session: bool,
    pub pick_login: bool,
}

#[cfg(any(unix, windows))]
mod local {
    use std::{
        collections::VecDeque,
        future::pending,
        io::{self, Write},
        time::{Duration, Instant},
    };

    use ion_core::MachineError;
    use ion_runtime::{CancellationToken, CloseMode, Notice, RuntimeError, Session};
    use tokio::time::MissedTickBehavior;

    use super::{
        TerminalStart,
        tty::{self, Shutdown, Terminal},
    };
    use super::{
        actions::{compact_status, host_action, multi_provider, save_prefs},
        artifacts, auth, editor, replay,
    };
    use crate::app::{footer::Footer, history::log::Log, skill, turns::Admission};
    use crate::{Action, Mode, SessionSwitch, ShadowDiff, TuiApp, TuiError, TuiHost};

    #[path = "commands.rs"]
    mod commands;
    use commands::{completed, execute, open_status, stop};

    fn open(mode: Mode) -> io::Result<(Shutdown, Terminal, ShadowDiff<impl Write>, TuiApp)> {
        let signal = Shutdown::new()?;
        let tty = Terminal::open()?;
        let (w, h) = tty.size();
        let mut app = TuiApp::new(w, h);
        app.set_mode(mode);
        let mut out = ShadowDiff::with_modes(tty.output()?, tty.modes());
        out.set_inline_origin(tty.initial_cursor());
        out.probe_geometry(Terminal::probe);
        Ok((signal, tty, out, app))
    }

    pub async fn run_terminal_with_mode(session: &Session, mode: Mode) -> Result<(), TuiError> {
        let (mut signal, mut tty, mut out, mut app) = open(mode)?;
        drive(
            session,
            &(),
            &mut app,
            &mut tty,
            &mut out,
            &mut signal,
            &mut VecDeque::new(),
        )
        .await?;
        Ok(())
    }

    pub async fn run_terminal_with_host(
        session: &mut Session,
        mode: Mode,
        host: &impl TuiHost,
        start: TerminalStart,
    ) -> Result<(), TuiError> {
        let (mut signal, mut tty, mut out, mut app) = open(mode)?;
        app.apply_ui_prefs(host.ui_prefs());
        app.startup_notice = start.notice;
        let mut events = VecDeque::new();
        if let Some(text) = start.prompt {
            if start.hold_prompt
                || start.pick_session
                || start.pick_login
                || !session.settings().await?.model_available
                || session.status_detail().await?.passive()
            {
                app.composer.hold_prompt(&text);
            } else {
                app.queue_prompt(text, false);
            }
        }
        if start.pick_session {
            app.start_sessions();
        } else if start.pick_login {
            auth::menu(&mut app, host, false);
        }
        loop {
            let result = drive(
                session,
                host,
                &mut app,
                &mut tty,
                &mut out,
                &mut signal,
                &mut events,
            )
            .await?;
            let Some(next) = result else { return Ok(()) };
            switch_session(session, next, &mut app.status).await?;
            let mut next = TuiApp::new(app.terminal_size.0, app.terminal_size.1);
            next.set_mode(app.mode);
            next.header_lead_blank = app.header_consumed && app.next_item > 0;
            next.apply_ui_prefs(app.ui_prefs());
            next.composer = std::mem::take(&mut app.composer);
            next.status = app.status.take();
            app = next;
        }
    }

    async fn switch_session(
        session: &mut Session,
        next: SessionSwitch,
        status: &mut Option<String>,
    ) -> Result<(), TuiError> {
        let old = std::mem::replace(session, next.session);
        let closed = old.close_with(CloseMode::StopAndJoin).await;
        let retired = match next.retire {
            Some(retire) => retire.await,
            None => Ok(()),
        };
        let closed = closed.and_then(|report| {
            if report.cleanup_errors.is_empty() {
                Ok(())
            } else {
                Err(ion_runtime::ToolError::Cleanup(report.cleanup_errors.join("\n")).into())
            }
        });
        match (closed, retired) {
            (Err(err), Err(cleanup)) => {
                return Err(io::Error::other(format!(
                    "{err}; closing previous resources: {cleanup}"
                ))
                .into());
            }
            (Err(err), _) => return Err(err.into()),
            (_, Err(err)) => {
                let message = status.take().unwrap_or_else(|| "Switched sessions".into());
                *status = Some(format!("{message}; closing previous resources: {err}"));
            }
            _ => {}
        }
        Ok(())
    }

    async fn drive<W: Write>(
        session: &Session,
        host: &impl TuiHost,
        app: &mut TuiApp,
        tty: &mut Terminal,
        out: &mut ShadowDiff<W>,
        signal: &mut Shutdown,
        events: &mut VecDeque<crate::TermEvent>,
    ) -> Result<Option<SessionSwitch>, TuiError> {
        app.workspace_notice = host
            .workspace_notice(session)
            .await
            .unwrap_or_else(|err| Some(format!("Could not read session workspace: {err}")));
        // Detached read-only snapshot for full-content transcript Find; never
        // takes the writer lease, so it cannot block close or handoff.
        app.history = session
            .history()
            .ok()
            .and_then(crate::app::history::Reader::start);
        let (mut observer, status) = session.observe_with_status().await?;
        app.footer = Footer::read(session, host, multi_provider(host)).await?;
        app.update_complete();
        app.auto_compact_locked = host.auto_compact_locked();
        app.subagents_locked = host.subagents_locked();
        app.subagents = session.catalog().iter_specs().any(|s| s.name == "subagent");
        if let Some(s) = &app.footer.settings {
            app.auto_compact = s.auto_compact;
            if status.passive() && !s.model_available && app.startup_notice.is_none() {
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
                .set_price(s.model.clone(), app.footer.meta.pricing);
        }
        let mut task = status
            .running_turn()
            .map(|turn| Box::pin(session.wait_task(turn)));
        let mut replay = Some(Box::pin(replay::read(
            session,
            replay::Snapshot::new(app, status),
            app.transcript.rev(),
        )));
        let mut poll = tokio::time::interval(Duration::from_millis(8));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut command = None;
        let mut recovery: Option<CancellationToken> = None;
        let mut compact: Option<ion_runtime::Compaction> = None;
        let mut artifact = None;
        let mut log_page = None;
        let mut log_find = None;
        let mut files = None;
        let mut skills = skill::Jobs::new();
        // A startup picker has no underlying conversation to fall back to.
        let picking = app.sessions_scope().is_some();
        let mut sessions_load = None;
        let mut sessions_rest = None;
        let mut models_load = None;
        let mut tree_load = None;
        let mut branch = None;
        let mut scanned = 0;
        app.viewport.artifacts.enable();
        loop {
            let now = Instant::now();
            if !tty.read(now, events)? {
                // No terminal remains to authorize new input or observe a reply.
                // Return custody to the session owner; the CLI stops and joins.
                return Ok(None);
            }
            let before = app.ui_prefs();
            app.input(events)?;
            if picking
                && app.menu.is_none()
                && !matches!(app.actions.front(), Some(Action::Switch(_)))
            {
                clear_dock(app, out, false).await?;
                return Ok(None);
            }
            if matches!(app.actions.front(), Some(Action::Interrupt | Action::Exit))
                && let Some(cancel) = &recovery
            {
                cancel.cancel();
            }
            if std::mem::take(&mut app.cancel_compact)
                && let Some(job) = &compact
            {
                job.cancel();
            }
            if let Some(msg) = app.startup_notice.take() {
                app.status = Some(msg);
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
                    stop(session).await?;
                    clear_dock(app, out, false).await?;
                    return Err(io::Error::other(msg).into());
                }
                app.status = Some(msg);
            }
            if exiting {
                stop(session).await?;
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
                && (task.is_none() || app.actions.front().is_some_and(|a| !a.admits()))
                && let Some(action) = app.next_action()
            {
                // Host actions may await while newer keystrokes accumulate.
                drained = false;
                match action {
                    Action::Submit { .. }
                    | Action::Shell(_)
                    | Action::Interrupt
                    | Action::Resume => {
                        app.scheduler.immediate();
                        let cancel = CancellationToken::new();
                        recovery = (action == Action::Resume).then(|| cancel.clone());
                        command = Some(Box::pin(execute(session, host, action, cancel)));
                    }
                    Action::Compact(instructions) => {
                        app.scheduler.immediate();
                        match session.start_compact(instructions).await {
                            Ok(job) => {
                                app.status = None;
                                compact = Some(job);
                            }
                            Err(err) => {
                                app.manual_compact = Admission::Idle;
                                app.status = Some(compact_status(Err(err)));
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
                        app.scheduler.immediate();
                    }
                    Action::EditDraft => {
                        editor::edit(app, tty, out, signal).await?;
                    }
                    Action::ShowLogin => auth::menu(app, host, false),
                    Action::ShowLogout => auth::menu(app, host, true),
                    Action::Login(id) => {
                        auth::login(session, app, tty, out, host, &id, signal).await?;
                    }
                    Action::Logout(id) => {
                        auth::logout(session, host, app, &id).await?;
                    }
                    action => {
                        if let Some(next) = host_action(session, host, app, action).await {
                            return Ok(Some(next));
                        }
                        if picking {
                            let warning = app.status.take();
                            app.start_sessions();
                            if let Some(menu) = &mut app.menu {
                                menu.warning = warning;
                            }
                        }
                    }
                }
                app.update_complete();
            }
            skills.sync(
                app,
                drained,
                |cwd| host.discover_skills(cwd),
                |skill, args| skill::expand(host, skill, args),
            );
            let request = app.models_request();
            if models_load.as_ref().map(|(id, _)| *id) != request {
                models_load = request.and_then(|id| {
                    app.model_rows(id, host.models(), None);
                    app.models_request().map(|id| {
                        let refresh =
                            tokio::time::timeout(Duration::from_secs(15), host.discover_models());
                        (id, Box::pin(refresh))
                    })
                });
            }
            let scan = app.file_scan();
            if files.as_ref().map(|(id, _)| *id) != scan.map(|(id, _)| id) {
                files = scan.map(|(id, cwd)| {
                    (
                        id,
                        Box::pin(
                            host.discover_files(cwd.to_path_buf(), app.file_query().to_owned()),
                        ),
                    )
                });
            }
            if sessions_rest
                .as_ref()
                .is_some_and(|(token, _)| Some(*token) != app.sessions_scope())
            {
                sessions_rest = None;
            }
            let request = app.sessions_request();
            if sessions_load.as_ref().map(|(id, _)| *id) != request.map(|(id, _)| id) {
                sessions_load = request.map(|(id, all)| {
                    let cwd = app
                        .footer
                        .settings
                        .as_ref()
                        .filter(|_| !all)
                        .map(|s| s.cwd.clone());
                    let rest = sessions_rest.take().map(|(_, rows)| rows);
                    (id, Box::pin(super::sessions::page(host, cwd, rest)))
                });
            }
            let tree_request = app.tree_request();
            if tree_load.as_ref().map(|(id, _)| *id) != tree_request {
                tree_load = None;
                if let Some(id) = tree_request {
                    match session.history_binding() {
                        Some(source) => {
                            tree_load = Some((
                                id,
                                Box::pin(async move { host.tree_points(&source).await }),
                            ));
                        }
                        None => {
                            app.tree_loaded(id, Err("Session tree requires a saved session".into()))
                        }
                    }
                }
            }
            if branch.is_none()
                && std::mem::take(&mut app.footer.refresh)
                && let Some(s) = &app.footer.settings
            {
                let cwd = s.cwd.clone();
                branch = Some(tokio::task::spawn_blocking(move || {
                    crate::app::footer::branch(&cwd)
                }));
            }
            match app.render_with_cursor(now, out, || tty.recover_cursor()) {
                Ok(_) => app.complete.acknowledge(out),
                Err(TuiError::Io(err)) if tty::disconnected(&err) => return Ok(None),
                Err(err) => return Err(err),
            }

            if artifact.is_none() {
                artifact = artifacts::next(app, &mut scanned)
                    .map(|req| Box::pin(artifacts::read(session, req)));
            }
            if log_page.is_none() {
                log_page = app
                    .log
                    .as_ref()
                    .and_then(Log::request)
                    .cloned()
                    .map(|req| Box::pin(artifacts::log_page(session, req)));
            }
            let find = app.log.as_ref().and_then(Log::find_request);
            if log_find.as_ref().map(|(req, _)| req) != find.as_ref() {
                log_find = find.map(|req| {
                    let query = req.clone();
                    (
                        req,
                        Box::pin(async move { artifacts::find(session, &query).await }),
                    )
                });
            }
            tokio::select! {
                res = signal.recv(false) => return Err(TuiError::Signal(res?)),
                result = async {
                    match &mut branch {
                        Some(job) => job.await,
                        None => pending().await,
                    }
                } => {
                    branch = None;
                    if !app.footer.refresh {
                        app.footer.set_branch(result.ok().flatten());
                        app.scheduler.immediate();
                    }
                }
                page = async {
                    match &mut replay {
                        Some(read) => read.await,
                        None => pending().await,
                    }
                } => {
                    let next = replay::apply(app, page?, host);
                    app.footer.fresh = next.is_none() && app.transcript.items().is_empty();
                    replay = next.map(|snapshot| {
                        Box::pin(replay::read(session, snapshot, app.transcript.rev()))
                    });
                }
                // A lag snapshot must not resolve an admission whose receipt is still pending.
                notice = observer.recv(), if replay.is_none() && app.starting != Admission::InFlight => {
                    let Some(notice) = notice else { return Err(RuntimeError::Closed.into()) };
                    let lagged = matches!(notice, Notice::Lagged { .. });
                    if lagged || matches!(notice, Notice::TurnSettled { .. }) {
                        app.footer.refresh = true;
                    }
                    app.observe(notice, host)?;
                    if lagged {
                        let (next, status) = session.observe_with_status().await?;
                        observer = next;
                        if let Some(s) = &mut app.footer.settings {
                            s.context_tokens = session.settings().await?.context_tokens;
                        }
                        replay = Some(Box::pin(replay::read(session, replay::Snapshot::new(app, status), app.transcript.rev())));
                    }
                }
                (action, res) = async {
                    match &mut command {
                        Some(cmd) => cmd.await,
                        None => pending().await,
                    }
                } => {
                    command = None;
                    recovery = None;
                    if matches!((&action, &res), (Action::Submit { .. }, Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting))) {
                        // Compaction can acquire the runtime between settlement and admission.
                        open_status(session, app).await?;
                    }
                    if action.admits() && let Ok(Some(turn)) = &res {
                        task = Some(Box::pin(session.wait_task(*turn)));
                    }
                    completed(app, action, res)?;
                    app.update_complete();
                }
                end = async {
                    match &mut task {
                        Some(wait) => wait.await,
                        None => pending().await,
                    }
                }, if app.active.is_none() && command.is_none() => {
                    task = None;
                    commands::joined(app, end)?;
                }
                out = async {
                    match &mut compact {
                        Some(job) => job.wait().await,
                        None => pending().await,
                    }
                } => {
                    compact = None;
                    app.manual_compact = Admission::Idle;
                    app.status = Some(
                        if matches!(out, Ok(ion_runtime::CompactOutcome::Cancelled)) {
                            app.cancelled_compaction().into()
                        } else {
                            compact_status(out)
                        },
                    );
                    app.scheduler.immediate();
                }
                loaded = skills.wait() => {
                    if let Some((id, rows)) = loaded {
                        app.skills_loaded(id, rows);
                    }
                }
                (id, paths) = async {
                    match &mut files {
                        Some((id, scan)) => (*id, scan.await),
                        None => pending().await,
                    }
                } => {
                    files = None;
                    app.files_loaded(id, paths);
                }
                (id, rows) = async {
                    match &mut sessions_load {
                        Some((id, load)) => (*id, load.await),
                        None => pending().await,
                    }
                } => {
                    sessions_load = None;
                    let page = rows.map(|(page, rest)| {
                        sessions_rest = rest.map(|rows| (id, rows));
                        page
                    });
                    if picking && let Err(err) = &page {
                        return Err(io::Error::other(format!("Could not load sessions: {err}")).into());
                    }
                    app.sessions_loaded(id, page, sessions_rest.is_some());
                }
                (id, points) = async {
                    match &mut tree_load {
                        Some((id, load)) => (*id, load.await),
                        None => pending().await,
                    }
                } => {
                    tree_load = None;
                    app.tree_loaded(id, points);
                }
                (id, refresh) = async {
                    match &mut models_load {
                        Some((id, load)) => (*id, load.await),
                        None => pending().await,
                    }
                } => {
                    models_load = None;
                    let result = refresh.unwrap_or_else(|_| Err("Model refresh timed out; showing saved and cached models".into()));
                    app.model_rows(id, host.models(), Some(result));
                }
                (req, page) = async {
                    match &mut log_page {
                        Some(read) => read.await,
                        None => pending().await,
                    }
                } => {
                    log_page = None;
                    if let Some(log) = &mut app.log {
                        log.loaded(&req, page);
                        app.scheduler.immediate();
                    }
                }
                found = async {
                    match &mut log_find {
                        Some((_, job)) => job.await,
                        None => pending().await,
                    }
                } => {
                    if let Some((req, _)) = log_find.take() && let Some(log) = &mut app.log {
                        log.found(&req, found);
                        app.scheduler.immediate();
                    }
                }
                (req, preview) = async {
                    match &mut artifact {
                        Some(read) => read.await,
                        None => pending().await,
                    }
                } => {
                    artifact = None;
                    app.viewport.artifact_loaded(req.item, req.artifact.id, preview);
                    app.invalidate_search();
                    app.scheduler.immediate();
                }
                _ = poll.tick() => {}
            }
        }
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
    #[path = "tests.rs"]
    mod tests;
}

#[cfg(any(unix, windows))]
pub use local::{run_terminal_with_host, run_terminal_with_mode};

pub async fn run_terminal(session: &ion_runtime::Session) -> Result<(), crate::TuiError> {
    run_terminal_with_mode(session, crate::Mode::Inline).await
}

#[cfg(not(any(unix, windows)))]
pub async fn run_terminal_with_mode(
    _session: &ion_runtime::Session,
    _mode: crate::Mode,
) -> Result<(), crate::TuiError> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Ion requires a supported terminal",
    )
    .into())
}

#[cfg(not(any(unix, windows)))]
pub async fn run_terminal_with_host(
    session: &mut ion_runtime::Session,
    mode: crate::Mode,
    _host: &impl crate::TuiHost,
    _start: TerminalStart,
) -> Result<(), crate::TuiError> {
    run_terminal_with_mode(session, mode).await
}
