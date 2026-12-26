use nix::{errno::Errno, unistd::Pid};
use tokio::process::Child;

pub(crate) struct Group(pub(crate) Option<Pid>);

impl Group {
    pub(crate) fn kill(&mut self) -> Result<(), Errno> {
        use nix::sys::signal::{Signal, killpg};
        if let Some(pid) = self.0 {
            match killpg(pid, Signal::SIGKILL) {
                Ok(()) if cfg!(target_vendor = "apple") => {}
                Ok(()) | Err(Errno::ESRCH) => self.0 = None,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    pub(crate) async fn reaped(&mut self, kill: Result<(), Errno>) -> Result<(), Errno> {
        // Never signal this numeric group again once the leader's PID can be reused.
        let pid = self.0.take();
        // On Darwin, killpg can succeed for the shell while Seatbelt denies
        // signalling its children. It can also return EPERM for a zombie-only
        // group. In either case allow time to drain and require ESRCH.
        if cfg!(target_vendor = "apple")
            && matches!(kill, Ok(()) | Err(Errno::EPERM))
            && let Some(pid) = pid
        {
            let mut remaining = Errno::EBUSY;
            for delay in [0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 512] {
                if delay != 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                remaining = match nix::sys::signal::killpg(pid, None) {
                    Err(Errno::ESRCH) => return Ok(()),
                    Err(err) => err,
                    Ok(()) => Errno::EBUSY,
                };
            }
            return Err(kill.err().unwrap_or(remaining));
        }
        kill
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Running,
    Waitable,
    #[cfg(not(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "haiku",
        all(target_os = "linux", not(target_env = "uclibc")),
        target_vendor = "apple",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd",
    )))]
    Reaped,
}

impl Exit {
    pub fn exited(self) -> bool {
        self != Self::Running
    }

    pub fn reaped(self) -> bool {
        self.exited() && self != Self::Waitable
    }
}

pub(crate) use backend::Watch;

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "haiku",
    all(target_os = "linux", not(target_env = "uclibc")),
))]
mod backend {
    use super::*;

    pub(crate) struct Watch(Pid);

    impl Watch {
        pub const REAPS: bool = false;

        pub fn new(pid: Pid) -> Self {
            Self(pid)
        }

        pub fn poll(&mut self, _: &mut Child) -> Result<Exit, Errno> {
            use nix::sys::wait::{Id, WaitPidFlag as F, WaitStatus, waitid};

            // Keep the leader waitable until the final group signal has been sent.
            match waitid(Id::Pid(self.0), F::WEXITED | F::WNOHANG | F::WNOWAIT) {
                Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => Ok(Exit::Running),
                Ok(_) => Ok(Exit::Waitable),
                Err(err) => Err(err),
            }
        }
    }
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
))]
mod backend {
    use super::*;
    use nix::{
        fcntl::{FcntlArg, FdFlag, fcntl},
        sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue},
    };

    pub(crate) struct Watch {
        queue: Result<Kqueue, Errno>,
        exited: bool,
    }

    impl Watch {
        pub const REAPS: bool = false;

        pub fn new(pid: Pid) -> Self {
            let queue = Kqueue::new().and_then(|queue| {
                fcntl(&queue, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
                let event = KEvent::new(
                    pid.as_raw() as _,
                    EventFilter::EVFILT_PROC,
                    EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
                    FilterFlag::NOTE_EXIT,
                    0,
                    0,
                );
                queue.kevent(&[event], &mut [], Some(zero()))?;
                Ok(queue)
            });
            Self {
                exited: matches!(queue, Err(Errno::ESRCH)),
                queue,
            }
        }

        pub fn poll(&mut self, _: &mut Child) -> Result<Exit, Errno> {
            if !self.exited {
                let queue = self.queue.as_ref().map_err(|err| *err)?;
                let mut events = [KEvent::new(
                    0,
                    EventFilter::EVFILT_PROC,
                    EvFlags::empty(),
                    FilterFlag::empty(),
                    0,
                    0,
                )];
                match queue.kevent(&[], &mut events, Some(zero())) {
                    Ok(n) => self.exited = n != 0,
                    Err(Errno::EINTR) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(if self.exited {
                Exit::Waitable
            } else {
                Exit::Running
            })
        }
    }

    fn zero() -> nix::libc::timespec {
        nix::libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }
    }
}

#[cfg(not(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "haiku",
    all(target_os = "linux", not(target_env = "uclibc")),
    target_vendor = "apple",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd",
)))]
mod backend {
    use super::*;

    pub(crate) struct Watch;

    impl Watch {
        pub const REAPS: bool = true;

        pub fn new(_: Pid) -> Self {
            Self
        }

        pub fn poll(&mut self, child: &mut Child) -> Result<Exit, Errno> {
            match child.try_wait() {
                Ok(Some(_)) => Ok(Exit::Reaped),
                Ok(None) => Ok(Exit::Running),
                Err(err) => Err(Errno::from_raw(
                    err.raw_os_error().unwrap_or(nix::libc::EIO),
                )),
            }
        }
    }
}
