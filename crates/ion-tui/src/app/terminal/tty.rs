use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode, OFlags, open},
    termios::{tcgetattr, tcgetwinsize, ttyname},
};

use crate::{
    Decoder, FrameScheduler, TermEvent,
    screen::{Modes, terminal_size},
};

mod restore;

use restore::Guard;

pub(super) struct Terminal {
    fd: File,
    guard: Guard,
    modes: Modes,
    size: (u16, u16),
    decoder: Decoder,
    deadline: Option<Instant>,
    eof: bool,
}

impl Terminal {
    const ESCAPE: Duration = Duration::from_millis(40);

    pub fn open() -> io::Result<Self> {
        let path = ttyname(io::stdin(), Vec::new()).or_else(|_| ttyname(io::stdout(), Vec::new()));
        let fd = File::from(open(
            path.as_deref().unwrap_or(c"/dev/tty"),
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let saved = tcgetattr(&fd)?;
        let size = size(&fd)?;
        let mut raw = saved.clone();
        raw.make_raw();
        let modes = Modes::default();
        let guard = Guard::new(fd.try_clone()?, saved, modes.clone())?;
        guard.enable(&raw)?;
        let tty = Self {
            fd,
            guard,
            size,
            modes,
            decoder: Decoder::default(),
            deadline: None,
            eof: false,
        };
        write(&tty.fd, b"\x1b[?2004h", Duration::from_millis(100))?;
        tty.modes.set(Modes::PASTE);
        write(&tty.fd, b"\x1b[>5u", Duration::from_millis(100))?;
        tty.modes.set(Modes::PASTE | Modes::INLINE_KITTY);
        Ok(tty)
    }

    pub fn output(&self) -> io::Result<File> {
        self.fd.try_clone()
    }

    pub fn probe(fd: &File) -> Option<(u16, u16)> {
        size(fd).ok()
    }

    pub fn modes(&self) -> Modes {
        self.modes.clone()
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn read(&mut self, now: Instant, events: &mut VecDeque<TermEvent>) -> io::Result<bool> {
        if self.eof || !self.guard.active() {
            return Ok(false);
        }
        let (w, h) = match size(&self.fd) {
            Ok(size) => size,
            Err(e) if disconnected(&e) => return Ok(self.finish(events)),
            Err(e) => return Err(e),
        };
        if self.size != (w, h) {
            self.size = (w, h);
            events.push_front(TermEvent::Resize(w, h));
        }
        let mut buf = [0; 4096];
        if events.len() < FrameScheduler::INPUT_BATCH {
            match self.fd.read(&mut buf) {
                Ok(0) => return Ok(self.finish(events)),
                Ok(n) => {
                    events.extend(self.decoder.feed(&buf[..n]));
                    self.deadline = self.decoder.awaiting_escape().then_some(now + Self::ESCAPE);
                }
                Err(e) if disconnected(&e) => return Ok(self.finish(events)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.deadline.is_some_and(|at| now >= at) {
                        events.extend(self.decoder.expire_escape());
                        self.deadline = None;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn finish(&mut self, events: &mut VecDeque<TermEvent>) -> bool {
        self.eof = true;
        events.extend(self.decoder.finish());
        false
    }
}

fn size(fd: &File) -> io::Result<(u16, u16)> {
    let size = tcgetwinsize(fd)?;
    Ok(terminal_size(size.ws_col, size.ws_row))
}

pub(super) fn disconnected(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error().map(rustix::io::Errno::from_raw_os_error),
        Some(rustix::io::Errno::IO | rustix::io::Errno::NXIO | rustix::io::Errno::PIPE)
    )
}

fn write(mut fd: &File, mut buf: &[u8], timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !buf.is_empty() {
        match fd.write(buf) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted && Instant::now() < deadline => {
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(e);
                }
                let timeout = Timespec {
                    tv_sec: 0,
                    tv_nsec: left.subsec_nanos().into(),
                };
                match poll(&mut [PollFd::new(&fd, PollFlags::OUT)], Some(&timeout)) {
                    Ok(0) => return Err(e),
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(err) => return Err(err.into()),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) fn shutdown() -> io::Result<impl Future<Output = io::Result<()>>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut quit = signal(SignalKind::quit())?;
    let mut hup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {},
            _ = interrupt.recv() => {},
            _ = quit.recv() => {},
            _ = hup.recv() => {},
        }
        Ok(())
    })
}
