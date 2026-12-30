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
mod switch;

#[cfg(any(unix, windows))]
mod artifacts;

#[cfg(any(unix, windows))]
mod auth;

#[cfg(any(unix, windows))]
mod editor;

#[derive(Default)]
pub struct TerminalStart {
    pub program_resume: Option<ion_tui::screen::ProgramResume>,
    pub prompt: Option<String>,
    pub notice: Option<String>,
    pub hold_prompt: bool,
    pub pick_session: bool,
    pub pick_login: bool,
}

#[cfg(any(unix, windows))]
mod local;

use std::pin::Pin;

pub(super) type Work<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// One replaceable read. The view supplies the identity, not a cancellation
/// command. Dropping the future retires its result, not necessarily host I/O.
pub(super) struct Job<'a, T, K = u64>(Option<(K, Work<'a, T>)>);

impl<T, K> Default for Job<'_, T, K> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'a, T, K: PartialEq + Clone> Job<'a, T, K> {
    fn key(&self) -> Option<&K> {
        self.0.as_ref().map(|(key, _)| key)
    }

    pub(super) fn sync<F: Future<Output = T> + 'a>(
        &mut self,
        key: Option<&K>,
        start: impl FnOnce(&K) -> Option<F>,
    ) {
        if self.key() != key {
            self.0 = key.and_then(|key| {
                let work: Work<'a, T> = Box::pin(start(key)?);
                Some((key.clone(), work))
            });
        }
    }

    pub(super) fn sync_with<A, F: Future<Output = T> + 'a>(
        &mut self,
        request: Option<(K, A)>,
        start: impl FnOnce(A) -> F,
    ) {
        match request {
            Some((key, args)) => self.sync(Some(&key), |_| Some(start(args))),
            None => self.0 = None,
        }
    }

    pub(super) async fn wait(&mut self) -> (K, T) {
        let Some((key, work)) = &mut self.0 else {
            return std::future::pending().await;
        };
        // A losing select branch leaves the same future in place.
        let out = work.await;
        let key = key.clone();
        self.0 = None;
        (key, out)
    }
}

#[cfg(any(unix, windows))]
async fn optional<F: Future>(job: Option<F>) -> F::Output {
    match job {
        Some(job) => job.await,
        None => std::future::pending().await,
    }
}

#[cfg(any(unix, windows))]
use crate::{Action, Mode, ShadowDiff, Task, TuiApp, TuiError, TuiHost, app::host::task::Waits};
#[cfg(any(unix, windows))]
use ion_agent::Session;
#[cfg(any(unix, windows))]
use std::{
    collections::VecDeque,
    io::{self, Write},
};
#[cfg(any(unix, windows))]
use tty::{Shutdown, Terminal};

#[cfg(any(unix, windows))]
fn open(mode: Mode) -> io::Result<(Shutdown, Terminal, ShadowDiff<impl Write>, TuiApp)> {
    let signal = Shutdown::new()?;
    let tty = Terminal::open()?;
    let (w, h) = tty.size();
    let mut app = TuiApp::new(w, h);
    app.set_mode(mode);
    let out = ShadowDiff::with_modes(tty.output()?, tty.modes());
    #[cfg(unix)]
    let out = out.with_palette(tty.palette());
    #[cfg(unix)]
    let out = if std::env::var_os("TMUX").is_some_and(|s| !s.is_empty()) {
        out.with_reflow(22)
    } else {
        out
    };
    let mut out = out;
    out.set_inline_origin(tty.initial_cursor());
    out.probe_geometry(Terminal::probe);
    Ok((signal, tty, out, app))
}

#[cfg(any(unix, windows))]
/// Returning from the view does not stop the session. Its owner decides
/// whether to drain or stop outstanding work and joins cleanup.
pub async fn run_terminal_with_mode(session: &Session, mode: Mode) -> Result<(), TuiError> {
    let (mut signal, mut tty, mut out, mut app) = open(mode)?;
    local::drive(
        local::View {
            session,
            host: &(),
            waits: &mut Waits::default(),
        },
        &mut app,
        &mut tty,
        &mut out,
        &mut signal,
        &mut VecDeque::new(),
    )
    .await?;
    Ok(())
}

#[cfg(any(unix, windows))]
pub async fn run_terminal_with_host(
    current: &mut Task<impl TuiHost>,
    mode: Mode,
    start: TerminalStart,
) -> Result<(), TuiError> {
    let (mut signal, mut tty, mut out, mut app) = open(mode)?;
    let session = &current.session;
    let host = &current.host;
    let mut startup = start.pick_session;
    app.apply_ui_prefs(host.ui_prefs());
    app.session.startup_notice = start.notice;
    app.ui.program_resume = start.program_resume;
    let mut events = VecDeque::new();
    if let Some(text) = start.prompt {
        if start.hold_prompt
            || start.pick_session
            || start.pick_login
            || !session.settings().await?.model_available
            || session.status_detail().await?.passive()
        {
            app.ui.composer.hold_prompt(&text);
        } else {
            app.queue_prompt(text, false);
        }
    }
    if start.pick_session {
        // Inline rows cannot be retracted. Only the selected session owns a header.
        app.ui.inline_start = super::inline::Start::Picker;
        app.start_sessions();
    } else if start.pick_login {
        app.providers(host, None);
    }
    loop {
        let result = local::drive(
            local::View {
                session: &current.session,
                host: &current.host,
                waits: &mut current.waits,
            },
            &mut app,
            &mut tty,
            &mut out,
            &mut signal,
            &mut events,
        )
        .await;
        let had_recall = app.session.recall.is_some();
        if let Some(store) = app.session.recall.take() {
            store.finish().await;
        }
        let Some((target, action)) = result? else {
            return Ok(());
        };
        if matches!(action, Action::Handoff(..)) && current.session.history_path().is_none() {
            // No journal to park against. Keep unsent text editable, never queued.
            app.save_switch_draft();
        } else if !startup {
            app.switch_draft(&current.session, &target.session, !had_recall);
        }
        // The destination is already open. A failed open never costs us
        // the old writer; a successful one releases it before accepting input.
        std::mem::replace(current, target)
            .close(ion_agent::CloseMode::Drain)
            .await?;
        startup = false;
        app.reset_session();
        app.session.startup_notice = current.notice.take();
        match action {
            Action::Handoff(target, _) => {
                app.ui.status = Some(actions::model_status(
                    &target.id,
                    target.options.fast.unwrap_or(false),
                ));
            }
            Action::Tree(target) => {
                app.ui.status = Some(
                    if !target.text.is_empty() {
                        app.restore_prompt(&target.text);
                        "Navigated session tree — edit the restored prompt and submit"
                    } else if current.session.id() == &target.session {
                        "Navigated to the branch tip"
                    } else {
                        "Navigated to an earlier revision"
                    }
                    .into(),
                );
            }
            Action::Fork(target) => {
                app.restore_prompt(&target.text);
                app.ui.status = Some("Forked session — edit the restored prompt and submit".into());
            }
            Action::CloneSession => app.ui.status = Some("Cloned session".into()),
            _ => {}
        }
    }
}

pub async fn run_terminal(session: &ion_agent::Session) -> Result<(), crate::TuiError> {
    run_terminal_with_mode(session, crate::Mode::Inline).await
}

#[cfg(not(any(unix, windows)))]
pub async fn run_terminal_with_mode(
    _session: &ion_agent::Session,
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
    current: &mut crate::Task<impl crate::TuiHost>,
    mode: crate::Mode,
    _start: TerminalStart,
) -> Result<(), crate::TuiError> {
    run_terminal_with_mode(&current.session, mode).await
}
