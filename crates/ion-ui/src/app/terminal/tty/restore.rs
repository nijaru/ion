use std::{
    fs::File,
    io,
    panic::{self, PanicHookInfo},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use rustix::termios::{OptionalActions, Termios, tcsetattr};

use super::{drain_release, write};
use crate::screen::Modes;

type Hook = dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static;

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(super) struct Guard {
    tty: Arc<Restore>,
    prior: Option<Arc<Box<Hook>>>,
    pub(super) release_pending: bool,
}

struct Restore {
    fd: File,
    saved: Termios,
    modes: Modes,
    raw: Mutex<bool>,
}

impl Guard {
    pub(super) fn new(fd: File, saved: Termios, modes: Modes) -> io::Result<Self> {
        if ACTIVE.swap(true, Ordering::AcqRel) {
            return Err(io::Error::other("a raw Ion terminal is already active"));
        }
        let tty = Arc::new(Restore {
            fd,
            saved,
            modes,
            raw: Mutex::new(false),
        });
        let prior = Arc::new(panic::take_hook());
        let reset = tty.clone();
        let hook = prior.clone();
        panic::set_hook(Box::new(move |info| {
            let _ = reset.run(true, false);
            hook(info);
        }));
        Ok(Self {
            tty,
            prior: Some(prior),
            release_pending: false,
        })
    }

    pub(super) fn enable(&self) -> io::Result<()> {
        let mut active = self.tty.raw.lock().unwrap_or_else(|err| err.into_inner());
        let mut raw = self.tty.saved.clone();
        raw.make_raw();
        tcsetattr(&self.tty.fd, OptionalActions::Now, &raw)?;
        *active = true;
        Ok(())
    }

    pub(super) fn suspend(&self) -> io::Result<()> {
        self.tty.run(false, false)
    }

    pub(super) fn active(&self) -> bool {
        *self.tty.raw.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.tty.run(true, self.release_pending);
        let Some(prior) = self.prior.take() else {
            return;
        };
        let restore = move || {
            drop(panic::take_hook());
            let hook =
                Arc::try_unwrap(prior).unwrap_or_else(|prior| Box::new(move |info| prior(info)));
            panic::set_hook(hook);
            ACTIVE.store(false, Ordering::Release);
        };
        // Rust forbids changing the hook from a thread that is unwinding.
        if thread::panicking() {
            thread::scope(|scope| {
                let _ = scope.spawn(restore).join();
            });
        } else {
            restore();
        }
    }
}

impl Restore {
    fn run(&self, newline: bool, release_pending: bool) -> io::Result<()> {
        let mut raw = self.raw.lock().unwrap_or_else(|err| err.into_inner());
        // A suspended editor may have changed termios without enabling Ion's modes.
        let reset = if *raw {
            write(
                &self.fd,
                &self.modes.reset(newline),
                Duration::from_millis(500),
            )
        } else {
            Ok(())
        };
        // Pop both Kitty stacks before draining, while echo is still off.
        if *raw && reset.is_ok() && release_pending {
            drain_release(&self.fd);
        }
        loop {
            match tcsetattr(&self.fd, OptionalActions::Now, &self.saved) {
                Ok(()) => break,
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(err.into()),
            }
        }
        *raw = false;
        self.modes.set(0);
        #[cfg(target_os = "macos")]
        {
            // Darwin processes pending input on FIONREAD after switching back to canonical mode.
            let _ = rustix::io::ioctl_fionread(&self.fd);
        }
        reset
    }
}
