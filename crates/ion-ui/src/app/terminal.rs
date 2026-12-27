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
use crate::{Action, Mode, ShadowDiff, Tasks, TuiApp, TuiError, TuiHost, app::host::tasks::Waits};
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
            parked: &[],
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
    tasks: &mut Tasks<impl TuiHost>,
    mode: Mode,
    start: TerminalStart,
) -> Result<(), TuiError> {
    let (mut signal, mut tty, mut out, mut app) = open(mode)?;
    let session = &tasks.current.session;
    let host = &tasks.current.host;
    let mut startup = start.pick_session;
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
        // Inline rows cannot be retracted. Only the selected session owns a header.
        app.inline_start = super::inline::Start::Picker;
        app.start_sessions();
    } else if start.pick_login {
        app.providers(host, None);
    }
    loop {
        let result = local::drive(
            local::View {
                session: &tasks.current.session,
                host: &tasks.current.host,
                waits: &mut tasks.current.waits,
                parked: &tasks.parked,
            },
            &mut app,
            &mut tty,
            &mut out,
            &mut signal,
            &mut events,
        )
        .await;
        let store = app.recall.take();
        let (target, action) = match result {
            Ok(Some(next)) => next,
            done => {
                if let Some(store) = store {
                    store.finish().await;
                }
                return done.map(|_| ());
            }
        };
        // /new has always let the user move queued prompts to a blank
        // editor for review. Never move a draft behind a recalled command.
        let carry_queue = action == Action::New && !app.composer.has_draft();
        if !carry_queue {
            app.save_switch_draft();
            if let Some(status) = &mut app.status {
                status.push_str(" in previous session");
            }
        }
        let anchor = tasks.attach(target, &mut app, startup).await?;
        startup = false;
        if let Some(store) = store {
            store.finish().await;
        }
        if carry_queue {
            app.save_switch_draft();
        }
        match action {
            Action::Tree(target) => {
                app.status = Some(
                    if !target.text.is_empty() {
                        app.restore_prompt(&target.text);
                        "Navigated session tree — edit the restored prompt and submit"
                    } else if tasks.current.session.id() == &target.session {
                        "Navigated to the branch tip"
                    } else {
                        "Navigated to an earlier revision"
                    }
                    .into(),
                );
            }
            Action::Fork(target) => {
                app.restore_prompt(&target.text);
                app.status = Some("Forked session — edit the restored prompt and submit".into());
            }
            Action::CloneSession => app.status = Some("Cloned session".into()),
            _ => {}
        }
        let mut next = TuiApp::new(app.terminal_size.0, app.terminal_size.1);
        next.set_mode(app.mode);
        // Resolve against each replay prefix, not a saved layout. Navigation
        // during loading can replace the anchor before its item arrives.
        next.viewport.set_anchor(anchor);
        next.inline_start = app.inline_start.next_session();
        next.apply_ui_prefs(app.ui_prefs());
        // The terminal may have resized while this draft was parked.
        app.composer.set_wrap_width(next.composer.wrap_width());
        next.composer = std::mem::take(&mut app.composer);
        next.parked = std::mem::take(&mut app.parked);
        next.inbox = std::mem::take(&mut app.inbox);
        next.status = app.status.take();
        app = next;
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
    tasks: &mut crate::Tasks<impl crate::TuiHost>,
    mode: crate::Mode,
    _start: TerminalStart,
) -> Result<(), crate::TuiError> {
    run_terminal_with_mode(&tasks.current.session, mode).await
}
