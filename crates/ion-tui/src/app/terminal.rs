#[cfg(unix)]
mod tty;

#[cfg(windows)]
#[path = "terminal/windows.rs"]
mod tty;

#[cfg(any(unix, windows))]
mod replay;

#[cfg(any(unix, windows))]
mod actions;

#[cfg(any(unix, windows))]
mod artifacts;

#[derive(Default)]
pub struct TerminalStart {
    pub prompt: Option<String>,
    pub notice: Option<String>,
    pub pick_session: bool,
}

#[cfg(any(unix, windows))]
mod local {
    use std::{
        collections::VecDeque,
        future::pending,
        io::{self, Write},
        pin::Pin,
        time::{Duration, Instant},
    };

    use ion_core::{JournalError, MachineError, RecoveryProof, TurnId};
    use ion_runtime::{CloseMode, Notice, RuntimeError, Session, ToolError};
    use ion_wire::{ContentPart, Message, Role};
    use tokio::time::MissedTickBehavior;

    use super::{
        TerminalStart,
        tty::{self, Terminal, shutdown},
    };
    use super::{
        actions::{host_action, multi_provider, open_models},
        artifacts, replay,
    };
    use crate::app::{
        footer::Footer,
        turns::{Admission, Stop},
    };
    use crate::{Action, Intent, Mode, ShadowDiff, TuiApp, TuiError, TuiHost};

    pub async fn run_terminal_with_mode(session: &Session, mode: Mode) -> Result<(), TuiError> {
        let signal = shutdown()?;
        tokio::pin!(signal);
        let mut tty = Terminal::open()?;
        let (w, h) = tty.size();
        let mut app = TuiApp::new(w, h);
        app.set_mode(mode);
        let mut out = ShadowDiff::with_modes(tty.output()?, tty.modes());
        out.set_inline_origin(tty.initial_cursor());
        out.probe_geometry(Terminal::probe);
        drive(
            session,
            &(),
            &mut app,
            &mut tty,
            &mut out,
            signal.as_mut(),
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
        let signal = shutdown()?;
        tokio::pin!(signal);
        let mut tty = Terminal::open()?;
        let (w, h) = tty.size();
        let mut app = TuiApp::new(w, h);
        app.apply_ui_prefs(host.ui_prefs());
        app.startup_notice = start.notice;
        app.set_mode(mode);
        let mut out = ShadowDiff::with_modes(tty.output()?, tty.modes());
        out.set_inline_origin(tty.initial_cursor());
        out.probe_geometry(Terminal::probe);
        let mut events = VecDeque::new();
        if start.pick_session {
            if let Some(text) = start.prompt {
                app.composer.paste(&text);
            }
            app.start_sessions();
        } else if let Some(text) = start.prompt {
            events.extend([
                crate::TermEvent::Paste(text),
                crate::TermEvent::Key(crate::Key::Enter),
            ]);
        }
        loop {
            let result = drive(
                session,
                host,
                &mut app,
                &mut tty,
                &mut out,
                signal.as_mut(),
                &mut events,
            )
            .await?;
            let Some(next) = result else { return Ok(()) };
            stop(session).await?;
            let old = std::mem::replace(session, next);
            let report = old.close_with(CloseMode::StopAndJoin).await?;
            if !report.cleanup_errors.is_empty() {
                return Err(io::Error::other(report.cleanup_errors.join("\n")).into());
            }
            let mut next = TuiApp::new(app.terminal_size.0, app.terminal_size.1);
            next.set_mode(app.mode);
            next.surface = app.surface;
            next.dock = app.dock;
            next.apply_ui_prefs(app.ui_prefs());
            next.composer = std::mem::take(&mut app.composer);
            app = next;
        }
    }

    async fn drive<W: Write>(
        session: &Session,
        host: &impl TuiHost,
        app: &mut TuiApp,
        tty: &mut Terminal,
        out: &mut ShadowDiff<W>,
        mut signal: Pin<&mut impl Future<Output = io::Result<()>>>,
        events: &mut VecDeque<crate::TermEvent>,
    ) -> Result<Option<Session>, TuiError> {
        app.workspace_notice = host
            .workspace_notice(session)
            .await
            .unwrap_or_else(|err| Some(format!("Could not read session workspace: {err}")));
        let (mut observer, status) = session.observe_with_status().await?;
        app.footer = Footer::read(session, host, multi_provider(host)).await?;
        if let Some(s) = &app.footer.settings {
            app.usage
                .set_price(s.model.clone(), app.footer.meta.pricing);
        }
        let mut replay = Some(Box::pin(replay::read(
            session,
            replay::Snapshot::new(app, status),
            app.transcript.rev(),
        )));
        let mut poll = tokio::time::interval(Duration::from_millis(8));
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut command = None;
        let mut artifact = None;
        let mut files = None;
        let mut sessions_load = None;
        let mut scanned = 0;
        app.viewport.artifacts.enable();
        loop {
            let now = Instant::now();
            let open = tty.read(now, events)?;
            app.input(events)?;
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
                && let Err(err) = host.save_ui_prefs(prefs)
            {
                let msg = format!("Could not save settings: {err}");
                if exiting {
                    stop(session).await?;
                    clear_dock(app, out).await?;
                    return Err(io::Error::other(msg).into());
                }
                app.status = Some(msg);
            }
            if exiting {
                stop(session).await?;
                clear_dock(app, out).await?;
                return Ok(None);
            }
            if app.actions.back() == Some(&Action::Models) {
                app.actions.pop_back();
                open_models(app, host);
            }
            if command.is_none()
                && let Some(action) = app.next_action()
            {
                match action {
                    Action::Submit { .. } | Action::Interrupt | Action::Resume => {
                        app.scheduler.immediate();
                        command = Some(Box::pin(execute(session, action)));
                    }
                    action => {
                        if let Some(next) = host_action(session, host, app, action).await {
                            return Ok(Some(next));
                        }
                    }
                }
            }
            let scan = app.file_scan();
            if files.as_ref().map(|(id, _)| *id) != scan.map(|(id, _)| id) {
                files =
                    scan.map(|(id, cwd)| (id, Box::pin(host.discover_files(cwd.to_path_buf()))));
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
                    (id, Box::pin(host.sessions(cwd)))
                });
            }
            if open {
                match app.render_with_cursor(now, out, || tty.recover_cursor()) {
                    Ok(_) => app.complete.acknowledge(out),
                    Err(TuiError::Io(err)) if tty::disconnected(&err) => return Ok(None),
                    Err(err) => return Err(err),
                }
            } else if events.is_empty() && command.is_none() {
                clear_dock(app, out).await?;
                return Ok(None);
            }

            if artifact.is_none() {
                artifact = artifacts::next(app, &mut scanned)
                    .map(|req| Box::pin(artifacts::read(session, req)));
            }
            tokio::select! {
                res = &mut signal => return res.map(|()| None).map_err(TuiError::from),
                page = async {
                    match &mut replay {
                        Some(read) => read.await,
                        None => pending().await,
                    }
                } => {
                    let next = replay::apply(app, page?, host);
                    replay = next.map(|snapshot| {
                        Box::pin(replay::read(session, snapshot, app.transcript.rev()))
                    });
                }
                // A lag snapshot must not resolve an admission whose receipt is still pending.
                notice = observer.recv(), if replay.is_none() && app.starting != Admission::InFlight => {
                    let Some(notice) = notice else { return Err(RuntimeError::Closed.into()) };
                    let lagged = matches!(notice, Notice::Lagged { .. });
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
                    if matches!((&action, &res), (Action::Submit { .. }, Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting))) {
                        // Compaction can acquire the runtime between settlement and admission.
                        open_status(session, app).await?;
                    }
                    completed(app, action, res)?;
                    app.update_complete();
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
                    app.sessions_loaded(id, rows);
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

    async fn stop(session: &Session) -> Result<(), RuntimeError> {
        match session.interrupt().await {
            Ok(report) if report.cleanup_errors.is_empty() => Ok(()),
            Ok(report) => Err(ToolError::Cleanup(report.cleanup_errors.join("\n")).into()),
            Err(RuntimeError::PassiveTurn(_)) => Ok(()),
            Err(err) => Err(err),
        }
    }

    async fn open_status(session: &Session, app: &mut TuiApp) -> Result<(), RuntimeError> {
        let st = session.status_detail().await?;
        app.sync_status(&st);
        Ok(())
    }

    async fn clear_dock<W: Write>(app: &TuiApp, out: &mut ShadowDiff<W>) -> Result<(), TuiError> {
        out.set_geometry(app.terminal_size);
        let flush = async {
            while out.drain()? == crate::WriteStatus::Accepted {
                out.begin_tick();
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
            out.clear_inline()?;
            while out.drain()? == crate::WriteStatus::Accepted {
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
            Ok::<_, io::Error>(())
        };
        match tokio::time::timeout(Duration::from_millis(100), flush).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) if tty::disconnected(&err) => Ok(()),
            Ok(Err(err)) => Err(err.into()),
            Err(err) => Err(io::Error::new(io::ErrorKind::TimedOut, err).into()),
        }
    }

    async fn resume(session: &Session) -> Result<Option<TurnId>, RuntimeError> {
        let st = session.status_detail().await?;
        match (st.passive, st.active_turn, st.generation) {
            (true, Some(turn), Some(generation)) => {
                session
                    .resume(RecoveryProof::CustodyLost {
                        session_id: session.id().clone(),
                        turn,
                        generation,
                    })
                    .await
            }
            _ => Ok(None),
        }
    }

    async fn execute(
        session: &Session,
        action: Action,
    ) -> (Action, Result<Option<TurnId>, RuntimeError>) {
        let res = match &action {
            Action::Submit { intent, text } => {
                let msg = Message {
                    role: Role::User,
                    parts: vec![ContentPart::Text(text.clone())],
                };
                let res = match intent {
                    Intent::Steer(turn) => session.steer(*turn, None, msg).await,
                    Intent::Start | Intent::FollowUp => session.submit(msg).await,
                };
                res.map(|adm| Some(adm.turn()))
            }
            Action::Interrupt => session.interrupt().await.and_then(|report| {
                if report.cleanup_errors.is_empty() {
                    Ok(None)
                } else {
                    Err(RuntimeError::Tool(ToolError::Cleanup(
                        report.cleanup_errors.join("\n"),
                    )))
                }
            }),
            Action::Resume => resume(session).await,
            _ => Err(RuntimeError::InvalidConfig("invalid session action".into())),
        };
        (action, res)
    }

    fn completed(
        app: &mut TuiApp,
        action: Action,
        res: Result<Option<TurnId>, RuntimeError>,
    ) -> Result<(), TuiError> {
        app.scheduler.immediate();
        if action.admits() && !matches!(res, Ok(Some(_))) {
            app.admission_failed();
        }
        match (action, res) {
            (Action::Resume, Ok(turn)) => {
                if let Some(turn) = turn {
                    app.passive = false;
                    app.admitted(turn);
                } else {
                    app.status = Some("No paused turn to recover".into());
                }
            }
            (Action::Resume, Err(RuntimeError::Machine(MachineError::AuthorityMismatch))) => {
                app.status = Some(
                    "Resume refused: authority mismatch. Reopen with the original profile.".into(),
                );
            }
            (
                Action::Resume,
                Err(
                    err @ (RuntimeError::Machine(_)
                    | RuntimeError::PassiveTurn(_)
                    | RuntimeError::InvalidConfig(_)
                    | RuntimeError::Journal(JournalError::Busy(_) | JournalError::LeaseHeld)),
                ),
            ) => {
                app.status = Some(format!("Resume refused: {err}"));
            }
            (_, Ok(Some(turn))) => app.admitted(turn),
            (
                Action::Interrupt,
                res @ (Ok(None) | Err(RuntimeError::Tool(ToolError::Cleanup(_)))),
            ) => {
                app.stop = Stop::Idle;
                let status = app.restore_queue();
                app.status = Some(match res {
                    Err(err) => format!("{status} · {err}"),
                    Ok(_) => status.into(),
                });
            }
            (Action::Interrupt, Err(RuntimeError::PassiveTurn(_))) => {
                app.stop = Stop::Idle;
                app.passive = true;
            }
            (Action::Submit { text, .. }, Err(RuntimeError::PassiveTurn(turn))) => {
                app.activate(turn);
                app.passive = true;
                app.restore(text, "Type /recover to recover the paused turn");
            }
            (
                Action::Submit { intent, text },
                Err(RuntimeError::Machine(MachineError::TurnActive(_)) | RuntimeError::Compacting),
            ) => {
                if intent == Intent::FollowUp || app.compacting {
                    app.follow_ups.push_front(text);
                } else {
                    app.restore(text, "A turn is already active");
                }
            }
            (
                Action::Submit {
                    intent: Intent::Steer(turn),
                    text,
                },
                Err(RuntimeError::Machine(MachineError::StaleTurn { active, .. })),
            ) => {
                app.settle(turn);
                if let Some(turn) = active {
                    app.activate(turn);
                }
                app.follow_ups.push_front(text);
            }
            (
                Action::Submit {
                    intent: Intent::Steer(_),
                    text,
                },
                Err(RuntimeError::Machine(MachineError::InvalidEvent(s))),
            ) if s == "turn is stopping" => {
                app.restore(text, "Target turn is stopping");
            }
            (_, Err(err)) => return Err(err.into()),
            (_, Ok(None)) => {}
        }
        Ok(())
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
