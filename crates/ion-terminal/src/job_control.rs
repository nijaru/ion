//! The opt-in CLI SIGTSTP listener follows physical terminal ownership.

use std::io;
use std::mem::MaybeUninit;
use std::sync::Mutex;

use tokio::signal::unix::{Signal, SignalKind, signal};

// Tokio installs its handler once per process, even when all receivers drop.
// Remember that action so we can unhook it while the shell or an editor owns
// the terminal and reinstall it for successive startup/chat surfaces.
static HANDLER: Mutex<Option<libc::sigaction>> = Mutex::new(None);

pub(super) struct JobControl {
    inherited: libc::sigaction,
    handler: libc::sigaction,
    active: Option<Signal>,
}

impl JobControl {
    pub(super) fn enter() -> io::Result<Self> {
        // The physical owner registry has already reserved the terminal. An
        // opting-in host must not have another owner of SIGTSTP.
        let mut registered = HANDLER
            .lock()
            .map_err(|_| io::Error::other("job control handler registry is poisoned"))?;
        let inherited = current_action()?;
        let active = signal(SignalKind::from_raw(libc::SIGTSTP))?;
        let handler = match *registered {
            Some(action) => action,
            None => {
                let action = current_action()?;
                *registered = Some(action);
                action
            }
        };
        set_action(&handler)?;
        Ok(Self {
            inherited,
            handler,
            active: Some(active),
        })
    }

    pub(super) fn release(&mut self) -> io::Result<()> {
        if self.active.is_some() {
            set_action(&self.inherited)?;
            // Don't carry notifications on this receiver into the next
            // foreground acquisition.
            self.active = None;
        }
        Ok(())
    }

    pub(super) fn reacquire(&mut self) -> io::Result<()> {
        if self.active.is_none() {
            let listener = signal(SignalKind::from_raw(libc::SIGTSTP))?;
            set_action(&self.handler)?;
            self.active = Some(listener);
        }
        Ok(())
    }

    pub(super) async fn requested(control: Option<&mut Self>) {
        match control.and_then(|control| control.active.as_mut()) {
            Some(signal) => {
                signal.recv().await;
            }
            None => std::future::pending().await,
        }
    }
}

impl Drop for JobControl {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[expect(
    unsafe_code,
    reason = "save the native SIGTSTP action before changing it"
)]
fn current_action() -> io::Result<libc::sigaction> {
    let mut action = MaybeUninit::uninit();
    // SAFETY: Query-only operation with a valid signal and writable output;
    // POSIX initializes the output action on success.
    unsafe {
        if libc::sigaction(libc::SIGTSTP, std::ptr::null(), action.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(action.assume_init())
    }
}

#[expect(
    unsafe_code,
    reason = "temporarily switch between known SIGTSTP dispositions"
)]
fn set_action(action: &libc::sigaction) -> io::Result<()> {
    // SAFETY: The action came from the kernel for this same signal. Its
    // inherited handler or Tokio's process-lifetime handler remains valid.
    if unsafe { libc::sigaction(libc::SIGTSTP, action, std::ptr::null_mut()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
