use std::{fs::File, io, time::Duration};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    process::{Pid, Signal, getpgrp, kill_process_group},
    termios::{tcgetpgrp, tcsetpgrp},
};

use super::Terminal;

pub(in crate::app::terminal) struct Job<'a> {
    tty: &'a Terminal,
    group: Pid,
    foreground: bool,
    running: bool,
}

impl<'a> Job<'a> {
    pub fn new(tty: &'a Terminal, child: &tokio::process::Child) -> io::Result<Self> {
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("editor has no process group"))?;
        Ok(Self {
            tty,
            group,
            foreground: false,
            running: true,
        })
    }

    pub fn start(&mut self) -> io::Result<()> {
        if tcgetpgrp(&self.tty.fd) == Ok(getpgrp()) {
            match foreground(self.tty.fd.get_ref(), self.group) {
                Ok(()) => self.foreground = true,
                Err(Errno::NOTTY | Errno::PERM | Errno::SRCH) => return Ok(()),
                Err(err) => return Err(err.into()),
            }
            // The editor may have tried to read before the foreground handoff.
            let _ = kill_process_group(self.group, Signal::CONT);
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        let _ = kill_process_group(self.group, Signal::KILL);
        self.running = false;
    }

    pub fn finish(&mut self) {
        self.running = false;
    }

    pub async fn hangup(&self) -> io::Error {
        loop {
            let mut fds = [PollFd::new(&self.tty.fd, PollFlags::IN)];
            match poll(&mut fds, Some(&Timespec::default())) {
                Ok(_)
                    if fds[0]
                        .revents()
                        .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) =>
                {
                    return Errno::IO.into();
                }
                Ok(_) | Err(Errno::INTR) => (),
                Err(err) => return err.into(),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        if self.running {
            self.stop();
        }
        if self.foreground {
            let _ = foreground(self.tty.fd.get_ref(), getpgrp());
        }
        let _ = self.tty.guard.suspend();
    }
}

#[allow(unsafe_code)]
fn foreground(fd: &File, group: Pid) -> rustix::io::Result<()> {
    use signal_hook::consts::{SIGTTIN, SIGTTOU};
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    // SAFETY: POSIX SIG_IGN is 1 on supported Unix targets. Restore the opaque
    // handlers synchronously, before yielding or spawning another process.
    unsafe {
        let input = signal(SIGTTIN, 1);
        let output = signal(SIGTTOU, 1);
        let result = rustix::io::retry_on_intr(|| tcsetpgrp(fd, group));
        signal(SIGTTOU, output);
        signal(SIGTTIN, input);
        result
    }
}
