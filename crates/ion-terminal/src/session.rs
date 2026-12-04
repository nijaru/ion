use std::fs::File;
use std::io::{self, IsTerminal, Stdout, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock, Mutex, MutexGuard, Once, TryLockError, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

#[cfg(test)]
use crossterm::SynchronizedUpdate;
use crossterm::terminal;
use tokio::sync::Notify;

use crate::input::{InputEvent, InputStream};
use crate::publication::PreparedPaint;
use crate::requirements::TerminalRequirements;
use crate::{PaintReceipt, ProgramStatus, Screen};

#[path = "job_control.rs"]
mod job_control;
use job_control::JobControl;

#[path = "modes.rs"]
mod modes;
use modes::{ExternalCustody, PrivateMode, TerminalState};

#[path = "secret.rs"]
mod secret;
pub use secret::SecretRejection;

type State = TerminalState<Stdout>;
static PANIC_OWNER: Mutex<Weak<Mutex<State>>> = Mutex::new(Weak::new());
static PANIC_HOOK: Once = Once::new();
// A process panic invalidates the live lease even when either mutex is busy.
// It is an event generation, not a second owner of physical mode custody.
static PANIC_GENERATION: LazyLock<Arc<AtomicU64>> = LazyLock::new(|| Arc::new(AtomicU64::new(0)));
// Notification only wakes intake; the generation still determines lease validity.
static PANIC_WAKE: Notify = Notify::const_new();

/// Output that mirrors bytes to the optional PTY capture without changing the
/// writer contract used by the renderer.
pub struct TerminalOutput<W> {
    output: W,
    capture: Option<File>,
}

impl<W: Write> TerminalOutput<W> {
    pub fn new(output: W, capture_path: Option<&Path>) -> io::Result<Self> {
        let capture = capture_path
            .map(|path| {
                File::create(path).map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!("terminal capture {}: {err}", path.display()),
                    )
                })
            })
            .transpose()?;
        Ok(Self { output, capture })
    }

    fn from_environment(output: W) -> io::Result<Self> {
        let capture_path = std::env::var_os("ION_TERMINAL_CAPTURE").map(PathBuf::from);
        Self::new(output, capture_path.as_deref())
    }
}

impl<W: Write> Write for TerminalOutput<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.output.write(bytes)?;
        if written > 0
            && let Some(capture) = &mut self.capture
        {
            capture.write_all(&bytes[..written])?;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()?;
        if let Some(capture) = &mut self.capture {
            capture.flush()?;
        }
        Ok(())
    }
}

/// A synchronous output lease. Physical writes cannot race panic restoration
/// or a keyboard-stack/screen transition. Never retain it across an await.
pub struct TerminalWriter<'a>(MutexGuard<'a, State>);

impl Write for TerminalWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.usable()?;
        let result = self.0.output.write(bytes);
        if result.is_err() {
            self.0.fail();
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.usable()?;
        let result = self.0.output.flush();
        if result.is_err() {
            self.0.fail();
        }
        result
    }
}

/// The process's exclusive physical terminal owner. Normal transitions,
/// output, and the panic hook use the same mode custody and output lock.
pub struct TerminalSession {
    // Drop the signal scope before relinquishing the physical owner registry.
    job_control: Option<JobControl>,
    state: Arc<Mutex<State>>,
    input: InputStream,
}

impl TerminalSession {
    /// Probe chat I/O without taking custody or changing terminal modes.
    /// Input uses the controlling terminal, not the process's stdin.
    pub fn check_available() -> io::Result<()> {
        if !io::stdout().is_terminal() {
            return Err(io::Error::other("standard output is not a terminal"));
        }
        File::open("/dev/tty").map(|_| ())
    }

    pub async fn enter() -> io::Result<Self> {
        Self::with_requirements(TerminalRequirements::default()).await
    }

    pub async fn with_requirements(requirements: TerminalRequirements) -> io::Result<Self> {
        Self::enter_owner(requirements, false).await
    }

    /// Trap SIGTSTP while raw modes are owned by this terminal. The host must
    /// reserve SIGTSTP for this terminal client and service suspension requests
    /// through `next_input_with_job_control` and `suspend_to_job_control`.
    pub async fn enter_with_job_control() -> io::Result<Self> {
        Self::enter_owner(TerminalRequirements::default(), true).await
    }

    async fn enter_owner(
        requirements: TerminalRequirements,
        job_control: bool,
    ) -> io::Result<Self> {
        install_panic_hook();
        let state = {
            let mut owner = PANIC_OWNER
                .lock()
                .map_err(|_| io::Error::other("terminal owner registry is poisoned"))?;
            if owner.upgrade().is_some() {
                return Err(io::Error::other("terminal already has a physical owner"));
            }
            let state = Arc::new(Mutex::new(TerminalState::new(
                TerminalOutput::from_environment(io::stdout())?,
                requirements,
                Arc::clone(&PANIC_GENERATION),
            )));
            *owner = Arc::downgrade(&state);
            state
        };
        let mut session = Self {
            state,
            input: InputStream::new()?,
            job_control: job_control.then(JobControl::enter).transpose()?,
        };
        session.lock().activate()?;
        session.probe_capabilities(true).await?;
        Ok(session)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(state) => state,
            Err(error) => {
                let mut state = error.into_inner();
                state.fail();
                state
            }
        }
    }

    pub fn output(&mut self) -> io::Result<TerminalWriter<'_>> {
        let state = self.lock();
        state.usable()?;
        Ok(TerminalWriter(state))
    }

    pub fn check_active(&self) -> io::Result<()> {
        self.lock().usable()
    }

    /// Replace Ion's OSC 7501 root record. The physical owner serializes this
    /// with drawing and mode transitions; callers emit only on state changes.
    pub fn publish_status(&mut self, status: ProgramStatus) -> io::Result<()> {
        let mut output = self.output()?;
        output.write_all(status.sequence())?;
        output.flush()
    }

    /// Read only terminal input. Secret entry and attached process views defer
    /// pending suspension requests until the resumable frontend takes over.
    pub async fn next_input(&mut self) -> Option<io::Result<InputEvent>> {
        self.read_input(false).await
    }

    pub async fn next_input_with_job_control(&mut self) -> Option<io::Result<InputEvent>> {
        self.read_input(true).await
    }

    async fn read_input(&mut self, job_control: bool) -> Option<io::Result<InputEvent>> {
        loop {
            // notify_waiters reaches futures created before the notification,
            // even before their first poll. Create this before checking custody
            // so a panic between the check and await cannot strand idle intake.
            let panicked = PANIC_WAKE.notified();
            if let Err(error) = self.check_active() {
                return Some(Err(error));
            }
            let event = tokio::select! {
                biased;
                () = panicked => continue,
                () = JobControl::requested(self.job_control.as_mut()), if job_control => {
                    Some(Ok(InputEvent::SuspendRequested))
                },
                event = self.input.next() => event,
            };
            if let Err(error) = self.check_active() {
                return Some(Err(error));
            }
            return event;
        }
    }

    async fn negotiate_keyboard(&mut self) -> io::Result<()> {
        if !self.lock().requirements.keyboard_enhancement {
            return Ok(());
        }
        // Queries use the same intake as keys; the output lease ends before waiting.
        self.output()?.write_all(b"\x1b[?u\x1b[c")?;
        self.output()?.flush()?;
        let support = self.input.keyboard_support().await?;
        self.lock().set_keyboard_support(support)
    }

    async fn negotiate_graphemes(&mut self) -> io::Result<()> {
        if !self.input.begin_grapheme_probe() {
            return Ok(());
        }
        self.output()?.write_all(b"\x1b[?2027$p")?;
        self.output()?.flush()?;
        let mode = self
            .input
            .grapheme_observation()
            .await
            .inspect_err(|_| self.lock().fail())?;
        self.lock().set_mode(PrivateMode::Graphemes, mode)
    }

    /// Snapshot of terminal-reported values, with no presentation fallbacks.
    pub fn colors(&self) -> crate::TerminalColors {
        self.input.colors()
    }

    /// Observations are stale, a probe was cancelled, or a drained old mode
    /// report made fresh capture possible. Intake never issues queries.
    pub fn colors_need_refresh(&self) -> bool {
        self.input.colors_need_refresh()
    }

    /// Explicitly sample defaults and ANSI colors using the single input reader.
    /// Missing color values are normal; query waiting is bounded to 100ms.
    /// Incomplete framing is reported through ordinary input rejection. Call
    /// only while owning ordinary UI output, not during secrets or attachment.
    pub async fn refresh_colors(&mut self) -> io::Result<()> {
        self.probe_capabilities(false).await
    }

    async fn probe_capabilities(&mut self, initial: bool) -> io::Result<()> {
        self.check_active()?;
        let query_keyboard = initial && self.lock().requirements.keyboard_enhancement;
        // Start colors first: starting a probe retires any older mode captures.
        // The two new DECRQM replies are identified by different mode numbers.
        let query_appearance = self.input.begin_color_probe(true);
        let query_graphemes = initial && self.input.begin_grapheme_probe();
        {
            let mut output = self.output()?;
            if query_keyboard {
                output.write_all(b"\x1b[?u\x1b[c")?;
            }
            if query_graphemes {
                output.write_all(b"\x1b[?2027$p")?;
            }
            if query_appearance {
                output.write_all(crate::colors::MODE_QUERY)?;
            }
            output.write_all(crate::colors::QUERY)?;
            output.flush()?;
        }
        // Never hold physical output custody across a read/await.
        let observed = self
            .input
            .terminal_observations(query_appearance, query_graphemes, query_keyboard)
            .await
            .inspect_err(|_| self.lock().fail())?;
        let mut state = self.lock();
        state.usable()?;
        if query_keyboard {
            state.set_keyboard_support(observed.keyboard)?;
        }
        if query_graphemes {
            state.set_mode(PrivateMode::Graphemes, observed.graphemes)?;
        }
        if query_appearance {
            state.set_mode(PrivateMode::AppearanceNotifications, observed.appearance)?;
        }
        Ok(())
    }

    /// Withdraw the mutable primary band before saving its cursor for an
    /// alternate viewport. Resizing a dormant draft/footer can otherwise move
    /// its saved cursor independently of the cells that identify it.
    pub async fn enter_alt_screen(&mut self, screen: &mut Screen) -> io::Result<()> {
        if !self.is_alt_screen()? {
            self.release_inline(screen).await?;
            self.lock().enter_alt_screen()?;
        }
        Ok(())
    }

    /// Yield only reconciled, unpublished primary cells. The parked cursor and
    /// cleared tail replace the old mutable footprint; committed scrollback and
    /// frontend publication acknowledgements remain untouched.
    pub async fn release_inline(&mut self, screen: &mut Screen) -> io::Result<()> {
        self.leave_alt_screen()?;
        screen.invalidate();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if self.try_release_inline(screen).await? {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| io::Error::other("could not safely release the inline surface"))?
    }

    pub async fn try_release_inline(&mut self, screen: &mut Screen) -> io::Result<bool> {
        if self.prepare_inline(screen).await?.is_none() {
            return Ok(false);
        }
        if screen.replay_pending() {
            // Leave the old primary display alone until its replacement can
            // be painted. A modal or an external program may open meanwhile.
            return Ok(true);
        }
        Ok(self
            .paint_inline(screen, |screen, out| screen.release_inline(out))?
            .is_some())
    }

    /// Pop only the alternate push before restoring the primary surface.
    pub fn leave_alt_screen(&mut self) -> io::Result<()> {
        self.lock().leave_alt_screen()
    }

    pub fn is_alt_screen(&self) -> io::Result<bool> {
        self.lock().is_alt_screen()
    }

    pub fn size(&self) -> io::Result<(u16, u16)> {
        self.lock().usable()?;
        terminal::size()
    }

    /// Observe the restored primary cursor alongside unchanged kernel geometry.
    /// Native reflow can lead the kernel; callers validate bounds/ownership only
    /// after resize settling. A change during the query defers the snapshot.
    pub async fn primary_geometry(&mut self) -> io::Result<Option<((u16, u16), (u16, u16))>> {
        if self.is_alt_screen()? {
            return Err(io::Error::other(
                "primary geometry queried on alternate screen",
            ));
        }
        self.input.take_resize_notifications();
        let size = self.size()?;
        self.output()?.write_all(b"\x1b[6n")?;
        self.output()?.flush()?;
        let cursor = self.input.cursor_position().await?;
        self.check_active()?;
        let current = self.size()?;
        if current != size || self.input.take_resize_notifications() {
            return Ok(None);
        }
        // Movement alone cannot authorize cancellation of active coding work.
        let Some(cursor) = cursor else {
            return Ok(None);
        };
        Ok(Some((size, cursor)))
    }

    /// Resolve native reflow before any inline publication, growth or paint.
    /// Neither the terminal output lease nor a frontend progress guard may be
    /// retained while waiting for CPR.
    pub async fn prepare_inline(&mut self, screen: &mut Screen) -> io::Result<Option<(u16, u16)>> {
        if self.is_alt_screen()? {
            return Err(io::Error::other(
                "inline preparation requires restored primary screen",
            ));
        }
        let notified = self.input.take_resize_notifications();
        let size = self.size()?;
        if notified {
            screen.note_resize(size);
        }
        if screen.is_dedicated() {
            return Ok(screen.prepare_replay(size).then_some(size));
        }
        if !notified {
            screen.observe_resize(size);
        }
        if screen.reconciliation_pending() {
            if !screen.reconciliation_ready() {
                return Ok(None);
            }
            let Some((size, cursor)) = self.primary_geometry().await? else {
                screen.note_resize(self.size()?);
                return Ok(None);
            };
            if !screen.reconcile_inline(&mut self.output()?, size.0, size.1, cursor)? {
                screen.note_resize(size);
                return Ok(None);
            }
            return Ok(Some(size));
        }
        Ok(Some(size))
    }

    /// Stage one inline publication/paint without physical effects. Check the
    /// geometry after layout, then publish the bytes under one output lease.
    /// This narrows, but cannot eliminate, a native resize during physical I/O.
    pub fn paint_inline(
        &mut self,
        screen: &mut Screen,
        paint: impl FnOnce(&mut Screen, &mut Vec<u8>) -> io::Result<()>,
    ) -> io::Result<Option<PaintReceipt>> {
        self.paint_screen(screen, false, paint)
    }

    /// Fullscreen shares the staged publication owner and geometry fence with
    /// inline; a rejected layout emits no bytes and installs no surface state.
    pub fn paint_fullscreen(
        &mut self,
        screen: &mut Screen,
        paint: impl FnOnce(&mut Screen, &mut Vec<u8>) -> io::Result<()>,
    ) -> io::Result<Option<PaintReceipt>> {
        self.paint_screen(screen, true, paint)
    }

    fn paint_screen(
        &mut self,
        screen: &mut Screen,
        fullscreen: bool,
        paint: impl FnOnce(&mut Screen, &mut Vec<u8>) -> io::Result<()>,
    ) -> io::Result<Option<PaintReceipt>> {
        if self.is_alt_screen()? != fullscreen {
            return Err(io::Error::other(
                "paint surface does not own the active terminal",
            ));
        }
        let synchronized = self.lock().requirements.synchronized_output;
        let prepared = PreparedPaint::new(screen, fullscreen, synchronized, paint)?;
        let geometry = self.size()?;
        prepared.publish(screen, geometry, &mut self.output()?)
    }

    /// Yield to an external terminal program, then reacquire before returning
    /// its result. The caller must release its mutable primary surface first.
    /// Retains the caller's termios baseline even if the program fails uncleanly.
    /// Reported foreign alternate screens are left before keyboard negotiation;
    /// on terminals without DECRQM 1049, the program must restore its own screen.
    /// Other unobservable foreign VT changes are not reset speculatively.
    ///
    /// Completion must mean the external user has relinquished the terminal.
    /// Cancelling this future leaves the session failed, not resumed; dropping
    /// it cannot terminate/reap an external process or asynchronously recover.
    pub async fn with_external<T, F, Fut>(&mut self, operation: F) -> io::Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let baseline = self.lock().caller_baseline()?;
        let mut custody = ExternalCustody {
            owner: Arc::clone(&self.state),
            completed: false,
        };
        self.restore()?;
        let result = operation().await;
        // Restore before reader acquisition: even a subsequent resume failure
        // must not leave the child's raw attributes as the caller's settings.
        self.lock().restore_external_baseline(baseline)?;
        self.reacquire_input()?;
        let report = if self.input.begin_surface_probe() {
            self.output()?.write_all(b"\x1b[?1049$p")?;
            self.output()?.flush()?;
            self.input.surface_observation().await?
        } else {
            None
        };
        self.lock().reconcile_external_surface(report)?;
        self.negotiate_keyboard().await?;
        self.negotiate_graphemes().await?;
        custody.completed = true;
        Ok(result)
    }

    /// Yield the terminal to the shell and stop the current Unix job group.
    /// The caller must release its mutable primary surface first. Returning
    /// from SIGTSTP (normally via `fg`) reacquires modes and keyboard custody;
    /// independently grouped tools are not stopped or cancelled here.
    pub async fn suspend_to_job_control(&mut self) -> io::Result<()> {
        {
            let mut output = self.output()?;
            output.write_all(crate::program_status::CLEAR_SEQUENCE)?;
            output.flush()?;
        }
        self.restore()?;
        rustix::process::kill_current_process_group(rustix::process::Signal::TSTP)?;
        let terminal = File::open("/dev/tty")?;
        while rustix::io::retry_on_intr(|| rustix::termios::tcgetpgrp(&terminal))?
            != rustix::process::getpgrp()
        {
            // `bg` is not permission to read shell input or capture its editing
            // modes. Stop again until `fg`; SIGSTOP also avoids a spinning loop
            // when job-control signals were inherited as ignored or are orphaned.
            rustix::process::kill_current_process_group(rustix::process::Signal::STOP)?;
        }
        // The shell may intentionally change stty while this job is stopped.
        // Unlike an external-program scope, this acquires its fresh baseline.
        self.reacquire_input()?;
        self.negotiate_keyboard().await?;
        self.negotiate_graphemes().await
    }

    fn reacquire_input(&mut self) -> io::Result<()> {
        if let Some(job_control) = &mut self.job_control {
            job_control.reacquire()?;
        }
        self.input.resume()?;
        self.input.reacquire_observations();
        self.lock().activate()
    }

    pub fn restore(&mut self) -> io::Result<()> {
        let input = self.input.suspend();
        let modes = self.lock().restore();
        // Restore inherited job-control behavior only after removing raw modes
        // and the input reader. An external editor can then stop normally.
        input.and(modes.and_then(|()| match &mut self.job_control {
            Some(job_control) => job_control.release(),
            None => Ok(()),
        }))
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn record_panic(generation: &AtomicU64) {
    // At exhaustion every newly acquired lease is invalid too; never wrap and
    // accidentally resurrect a prior lease.
    let _ = generation.try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
        value.checked_add(1)
    });
}

fn restore_on_panic<W: Write>(owner: &Mutex<TerminalState<W>>) {
    let mut state = match owner.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        // The panicking thread may already hold this lock. Another thread may
        // be between physical transitions. Neither permits a competing pop.
        Err(TryLockError::WouldBlock) => return,
    };
    let _ = state.restore();
    state.fail();
}

fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record_panic(&PANIC_GENERATION);
            PANIC_WAKE.notify_waiters();
            let owner = PANIC_OWNER
                .try_lock()
                .ok()
                .and_then(|owner| owner.upgrade());
            if let Some(owner) = owner {
                restore_on_panic(&owner);
            }
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_requirements_enable_paste_and_keyboard() {
        let requirements = TerminalRequirements::default();
        assert!(requirements.bracketed_paste);
        assert!(requirements.keyboard_enhancement);
    }

    #[test]
    fn synchronized_output_wraps_one_operation() {
        let mut output = TerminalOutput::new(Vec::new(), None).expect("output");
        output
            .sync_update(|output| output.write_all(b"frame"))
            .expect("sync update")
            .expect("frame");
        let text = String::from_utf8(output.output).expect("utf8");
        assert!(text.starts_with("\x1b[?2026h"));
        assert!(text.ends_with("\x1b[?2026l"));
        assert!(text.contains("frame"));
    }
}
