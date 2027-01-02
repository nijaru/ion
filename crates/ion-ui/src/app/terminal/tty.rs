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
use tokio::io::{Interest, unix::AsyncFd};

use crate::{
    Decoder, FrameScheduler, TermEvent,
    screen::{Modes, terminal_size},
};

mod cursor;
mod job;
pub(super) use job::Job;
mod restore;

use cursor::Reply;
use restore::Guard;

pub(super) struct Terminal {
    fd: AsyncFd<File>,
    resize: tokio::signal::unix::Signal,
    guard: Guard,
    modes: Modes,
    size: (u16, u16),
    decoder: Decoder,
    initial_cursor: Option<(u16, u16)>,
    probe_failed: bool,
    early: VecDeque<TermEvent>,
    deadline: Option<Instant>,
    eof: bool,
}

impl Terminal {
    pub fn open() -> io::Result<Self> {
        let path = ttyname(io::stdin(), Vec::new()).or_else(|_| ttyname(io::stdout(), Vec::new()));
        let fd = File::from(open(
            path.as_deref().unwrap_or(c"/dev/tty"),
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let saved = tcgetattr(&fd)?;
        let size = size(&fd)?;
        let modes = Modes::default();
        let guard = Guard::new(fd.try_clone()?, saved, modes.clone())?;
        guard.enable()?;
        // SAFETY: The owned File stays open and is never replaced during registration.
        #[expect(unsafe_code, reason = "AsyncFd requires a stable descriptor")]
        let fd = unsafe { AsyncFd::register(fd) }?;
        let mut tty = Self {
            fd,
            resize: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?,
            guard,
            size,
            modes,
            decoder: Decoder::default(),
            initial_cursor: None,
            probe_failed: false,
            early: VecDeque::new(),
            deadline: None,
            eof: false,
        };
        // The cursor probe also reads user input. Pasted returns must not submit it.
        tty.enable_input()?;
        let colors = matches!(
            std::env::var("COLORTERM").as_deref(),
            Ok("truecolor" | "24bit")
        ) && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
            && std::env::var_os("CLICOLOR").is_none_or(|v| v != "0");
        let mut query = Vec::new();
        if colors {
            tty.decoder.expect_colors();
            query.extend_from_slice(ion_tui::palette::QUERY);
        }
        query.extend_from_slice(cursor::QUERY);
        tty.initial_cursor = tty.probe_cursor(&query);
        Ok(tty)
    }

    fn enable_input(&self) -> io::Result<()> {
        write(
            self.fd.get_ref(),
            b"\x1b[?2004h",
            Duration::from_millis(100),
        )?;
        self.modes.set(Modes::PASTE);
        write(self.fd.get_ref(), b"\x1b[>7u", Duration::from_millis(100))?;
        self.modes.set(Modes::PASTE | Modes::INLINE_KITTY);
        Ok(())
    }

    pub fn suspend(&self) -> io::Result<()> {
        self.guard.suspend()
    }

    pub fn resume(&mut self) -> io::Result<Option<(u16, u16)>> {
        self.guard.enable()?;
        self.enable_input()?;
        self.size = size(self.fd.get_ref())?;
        Ok(self.recover_cursor())
    }

    pub fn editor_stdio(&self, cmd: &mut tokio::process::Command) -> io::Result<()> {
        // An editor must see a blocking tty even when Ion's stdio was redirected.
        let path = ttyname(self.fd.get_ref(), Vec::new())?;
        let fd = File::from(open(
            path.as_c_str(),
            OFlags::RDWR | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        cmd.process_group(0)
            .stdin(fd.try_clone()?)
            .stdout(fd.try_clone()?)
            .stderr(fd);
        Ok(())
    }

    pub fn initial_cursor(&self) -> Option<(u16, u16)> {
        self.initial_cursor
    }

    pub fn recover_cursor(&mut self) -> Option<(u16, u16)> {
        self.probe_cursor(cursor::QUERY)
    }

    pub fn palette(&self) -> Option<ion_tui::palette::Palette> {
        self.decoder.palette()
    }

    fn probe_cursor(&mut self, query: &[u8]) -> Option<(u16, u16)> {
        const TIMEOUT: Duration = Duration::from_millis(100);
        if self.probe_failed || self.decoder.input_pending() {
            return None;
        }
        let geometry = size(self.fd.get_ref()).ok()?;
        if geometry.0 < 2 {
            return None;
        }
        let at = Instant::now() + TIMEOUT;
        self.probe_failed = true;
        write(self.fd.get_ref(), query, TIMEOUT).ok()?;
        let mut input = Vec::new();
        let mut buf = [0; 4096];
        let mut cursor = None;
        while input.len() < buf.len() {
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: left.subsec_nanos().into(),
            };
            match poll(
                &mut [PollFd::new(self.fd.get_ref(), PollFlags::IN)],
                Some(&timeout),
            ) {
                Ok(0) => break,
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
            let end = buf.len() - input.len();
            match self.fd.get_ref().read(&mut buf[..end]) {
                Ok(0) => break,
                Ok(n) => {
                    input.extend_from_slice(&buf[..n]);
                    match cursor::take(&self.decoder, &mut input, geometry) {
                        Reply::Pending => {}
                        Reply::Ambiguous => break,
                        Reply::Cursor(x, y) => {
                            cursor = Some((x, y));
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
            }
        }
        // Disable future probing only when the terminal stayed silent; interleaved user input
        // can interrupt a single probe without meaning DSR is unsupported.
        self.probe_failed = cursor.is_none() && input.is_empty();
        let events = self.decode(&input);
        self.early.extend(events);
        self.deadline = self
            .decoder
            .escape_timeout()
            .map(|delay| Instant::now() + delay);
        cursor.filter(|_| size(self.fd.get_ref()).ok() == Some(geometry))
    }

    fn decode(&mut self, bytes: &[u8]) -> Vec<TermEvent> {
        let events = self.decoder.feed(bytes);
        // Rex may deliver the CSI-u release in a separate read just after
        // the confirming Ctrl+C. Legacy ^C and ordinary exits need no wait.
        if !bytes.is_empty() {
            self.guard.release_pending =
                matches!(events.last(), Some(TermEvent::Key(crate::Key::Ctrl('c'))))
                    && !bytes.ends_with(b"\x03")
                    && !bytes.ends_with(b":3u");
        }
        events
    }

    pub fn output(&self) -> io::Result<File> {
        self.fd.get_ref().try_clone()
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

    pub async fn ready(&mut self, reading: bool, writing: bool) -> io::Result<()> {
        // SIGWINCH wakes idle views promptly. Still sample size on each read:
        // terminals without a controlling process group may not deliver it.
        tokio::select! {
            _ = self.resize.recv() => {}
            // Keep readiness until a bounded input batch reaches WouldBlock.
            guard = self.fd.readable(), if reading => guard?.retain_ready(),
            ready = writable(&self.fd), if writing => ready?,
        }
        Ok(())
    }

    pub fn read(&mut self, now: Instant, events: &mut VecDeque<TermEvent>) -> io::Result<bool> {
        if self.eof || !self.guard.active() {
            return Ok(false);
        }
        let (w, h) = match size(self.fd.get_ref()) {
            Ok(size) => size,
            Err(e) if disconnected(&e) => return Ok(self.finish(events)),
            Err(e) => return Err(e),
        };
        if self.size != (w, h) {
            self.size = (w, h);
            events.push_front(TermEvent::Resize(w, h));
        }
        let room = FrameScheduler::INPUT_BATCH.saturating_sub(events.len());
        events.extend(self.early.drain(..room.min(self.early.len())));
        let mut buf = [0; 4096];
        if events.len() < FrameScheduler::INPUT_BATCH {
            match self
                .fd
                .try_io(Interest::READABLE, |mut fd| fd.read(&mut buf))
            {
                Ok(0) => return Ok(self.finish(events)),
                Ok(n) => {
                    events.extend(self.decode(&buf[..n]));
                    self.deadline = self.decoder.escape_timeout().map(|delay| now + delay);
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

    pub fn discard_typeahead(&mut self) -> io::Result<bool> {
        // An expired Esc can still join a delayed "[200~". While discarding
        // input, keep that prefix pending instead of rearming the composer
        // before the rest of the paste arrives.
        self.deadline = None;
        self.has_typeahead()
    }

    pub fn has_typeahead(&self) -> io::Result<bool> {
        // AsyncFd readiness can lag a host call. Check the actual descriptor
        // as well as any partial paste or key sequence in the decoder.
        if self.input_pending() {
            return Ok(true);
        }
        ready_now(self.fd.get_ref(), PollFlags::IN)
    }

    pub fn stalled_paste(&self, now: Instant) -> bool {
        self.decoder.stalled_paste(now)
    }

    pub fn input_pending(&self) -> bool {
        !self.early.is_empty() || self.decoder.input_pending()
    }

    fn finish(&mut self, events: &mut VecDeque<TermEvent>) -> bool {
        self.eof = true;
        events.extend(self.decoder.finish());
        false
    }
}

fn ready_now(fd: &File, flags: PollFlags) -> io::Result<bool> {
    match poll(&mut [PollFd::new(fd, flags)], Some(&Timespec::default())) {
        Ok(n) => Ok(n != 0),
        Err(rustix::io::Errno::INTR) => Ok(true),
        Err(err) => Err(err.into()),
    }
}

async fn writable(fd: &AsyncFd<File>) -> io::Result<()> {
    // The renderer writes through a duplicate, so Tokio's cached edge can
    // predate a blocked write. Clear it only if the tty is still full.
    fd.async_io(Interest::WRITABLE, |file| {
        if ready_now(file, PollFlags::OUT)? {
            Ok(())
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    })
    .await
}

fn drain_release(mut fd: &File) {
    // A release already in flight can arrive after the pop. Bound the wait
    // and stop at the CSI terminator, leaving subsequent shell input queued.
    let deadline = Instant::now() + Duration::from_millis(10);
    for _ in 0..32 {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: left.subsec_nanos().into(),
        };
        if !matches!(
            poll(&mut [PollFd::new(fd, PollFlags::IN)], Some(&timeout)),
            Ok(1)
        ) {
            break;
        }
        let mut byte = [0];
        if !matches!(fd.read(&mut byte), Ok(1))
            || !matches!(byte[0], 27 | b'[' | b'0'..=b'9' | b';' | b':')
        {
            break;
        }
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

#[cfg(test)]
#[tokio::test]
async fn cached_writable_edge_does_not_spin_while_output_is_blocked() {
    use std::os::unix::{io::OwnedFd, net::UnixStream};

    let (writer, mut reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    reader.set_nonblocking(true).unwrap();
    let file = File::from(OwnedFd::from(writer));
    // SAFETY: The registered file isn't replaced or closed during the test.
    #[expect(unsafe_code, reason = "AsyncFd requires a stable descriptor")]
    let fd = unsafe { AsyncFd::register(file) }.unwrap();
    writable(&fd).await.unwrap();
    let mut output = fd.get_ref().try_clone().unwrap();
    let mut buf = [0; 8192];
    while output.write(&buf).is_ok() {}
    let ready = writable(&fd);
    tokio::pin!(ready);
    tokio::select! {
        biased;
        _ = &mut ready => panic!("stale readiness after filling the socket"),
        () = std::future::ready(()) => {}
    }
    while reader.read(&mut buf).is_ok() {}
    tokio::time::timeout(Duration::from_secs(2), ready)
        .await
        .unwrap()
        .unwrap();
}

#[cfg(test)]
#[test]
fn input_tracks_paste_across_reads() {
    let mut decoder = Decoder::default();
    let now = Instant::now();
    for byte in b"\x1b[200~a\r\x1b[8;1R\x1b[201" {
        assert!(decoder.feed(&[*byte]).is_empty());
        let deadline = decoder.escape_timeout().map(|delay| now + delay);
        if deadline.is_some_and(|at| now + Duration::from_millis(100) >= at) {
            assert_eq!(
                decoder.expire_escape(),
                [TermEvent::Key(crate::Key::Escape)]
            );
        } else {
            assert!(decoder.input_pending());
        }
    }
    assert_eq!(
        decoder.feed(b"~"),
        [TermEvent::Paste("a\r\x1b[8;1R".into())]
    );
    assert!(!decoder.input_pending());
}

pub(super) struct Shutdown {
    term: tokio::signal::unix::Signal,
    int: Interrupt,
    quit: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
}

impl Shutdown {
    pub fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            int: Interrupt::new()?,
            quit: signal(SignalKind::quit())?,
            hup: signal(SignalKind::hangup())?,
        })
    }

    pub async fn recv(&mut self, _editor: bool) -> io::Result<u8> {
        tokio::select! {
            biased;
            _ = self.term.recv() => Ok(143),
            _ = self.hup.recv() => Ok(129),
            _ = self.quit.recv() => Ok(131),
            res = self.int.recv() => res.map(|()| 130),
        }
    }

    pub fn editor_done(&mut self) -> io::Result<()> {
        self.int.drain().map(|_| ())
    }
}

// Unlike Tokio's asynchronous signal broadcast, this pipe records SIGINT
// at delivery. A late reactor notification cannot resurrect a drained signal.
struct Interrupt {
    read: tokio::net::UnixStream,
    id: signal_hook::SigId,
}

impl Interrupt {
    fn new() -> io::Result<Self> {
        let (read, write) = std::os::unix::net::UnixStream::pair()?;
        read.set_nonblocking(true)?;
        let read = tokio::net::UnixStream::from_std(read)?;
        let id = signal_hook::low_level::pipe::register(signal_hook::consts::SIGINT, write)?;
        Ok(Self { read, id })
    }

    fn drain(&self) -> io::Result<bool> {
        let mut seen = false;
        let mut buf = [0; 256];
        loop {
            match self.read.try_read(&mut buf) {
                Ok(0) => return Err(io::ErrorKind::BrokenPipe.into()),
                Ok(_) => seen = true,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(seen),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    async fn recv(&self) -> io::Result<()> {
        loop {
            self.read.readable().await?;
            if self.drain()? {
                return Ok(());
            }
        }
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.id);
    }
}
