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
    paste: Paste,
    initial_cursor: Option<(u16, u16)>,
    cursor_probe: CursorProbe,
    early: VecDeque<TermEvent>,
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
        let modes = Modes::default();
        let guard = Guard::new(fd.try_clone()?, saved, modes.clone())?;
        guard.enable()?;
        let mut tty = Self {
            fd,
            guard,
            size,
            modes,
            decoder: Decoder::default(),
            paste: Paste::default(),
            initial_cursor: None,
            cursor_probe: CursorProbe::default(),
            early: VecDeque::new(),
            deadline: None,
            eof: false,
        };
        tty.initial_cursor = tty.probe_cursor();
        tty.enable_input()?;
        Ok(tty)
    }

    fn enable_input(&self) -> io::Result<()> {
        write(&self.fd, b"\x1b[?2004h", Duration::from_millis(100))?;
        self.modes.set(Modes::PASTE);
        write(&self.fd, b"\x1b[>5u", Duration::from_millis(100))?;
        self.modes.set(Modes::PASTE | Modes::INLINE_KITTY);
        Ok(())
    }

    pub fn suspend(&self) -> io::Result<()> {
        self.guard.suspend()
    }

    pub fn resume(&mut self) -> io::Result<Option<(u16, u16)>> {
        self.guard.enable()?;
        self.enable_input()?;
        self.size = size(&self.fd)?;
        Ok(self.recover_cursor())
    }

    pub fn editor_stdio(&self, cmd: &mut tokio::process::Command) -> io::Result<()> {
        // An editor must see a blocking tty even when Ion's stdio was redirected.
        let path = ttyname(&self.fd, Vec::new())?;
        let fd = File::from(open(
            path.as_c_str(),
            OFlags::RDWR | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        cmd.stdin(fd.try_clone()?)
            .stdout(fd.try_clone()?)
            .stderr(fd);
        Ok(())
    }

    pub fn initial_cursor(&self) -> Option<(u16, u16)> {
        self.initial_cursor
    }

    pub fn recover_cursor(&mut self) -> Option<(u16, u16)> {
        self.initial_cursor?;
        self.probe_cursor()
    }

    fn probe_cursor(&mut self) -> Option<(u16, u16)> {
        const TIMEOUT: Duration = Duration::from_millis(100);
        if !self.cursor_probe.ready(Instant::now(), &self.paste) {
            return None;
        }
        let geometry = size(&self.fd).ok()?;
        let at = Instant::now() + TIMEOUT;
        write(&self.fd, b"\x1b[6n", TIMEOUT).ok()?;
        let mut input = Vec::new();
        let mut buf = [0; 4096];
        let mut cursor = None;
        let mut timed_out = false;
        while input.len() < buf.len() {
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                timed_out = true;
                break;
            }
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: left.subsec_nanos().into(),
            };
            match poll(&mut [PollFd::new(&self.fd, PollFlags::IN)], Some(&timeout)) {
                Ok(0) => {
                    timed_out = true;
                    break;
                }
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(_) => break,
            }
            let end = buf.len() - input.len();
            match self.fd.read(&mut buf[..end]) {
                Ok(0) => break,
                Ok(n) => {
                    input.extend_from_slice(&buf[..n]);
                    match take_cursor(&mut input, geometry) {
                        Reply::Pending => {}
                        Reply::Paste => break,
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
        self.paste.feed(&input);
        if timed_out {
            self.cursor_probe.timeout(Instant::now(), &self.paste);
        }
        self.early.extend(self.decoder.feed(&input));
        self.deadline = self
            .decoder
            .awaiting_escape()
            .then(|| Instant::now() + Self::ESCAPE);
        cursor.filter(|_| size(&self.fd).ok() == Some(geometry))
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
        let room = FrameScheduler::INPUT_BATCH.saturating_sub(events.len());
        events.extend(self.early.drain(..room.min(self.early.len())));
        let mut buf = [0; 4096];
        if events.len() < FrameScheduler::INPUT_BATCH {
            match self.fd.read(&mut buf) {
                Ok(0) => return Ok(self.finish(events)),
                Ok(n) => {
                    self.paste.feed(&buf[..n]);
                    events.extend(self.decoder.feed(&buf[..n]));
                    self.deadline = self.decoder.awaiting_escape().then_some(now + Self::ESCAPE);
                }
                Err(e) if disconnected(&e) => return Ok(self.finish(events)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if self.deadline.is_some_and(|at| now >= at) {
                        if !self.paste.active {
                            self.paste.matched = 0;
                        }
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

#[derive(Default)]
struct CursorProbe {
    retry_at: Option<Instant>,
}

impl CursorProbe {
    const COOLDOWN: Duration = Duration::from_millis(500);

    fn ready(&self, now: Instant, paste: &Paste) -> bool {
        !paste.active && paste.matched == 0 && self.retry_at.is_none_or(|at| now >= at)
    }

    fn timeout(&mut self, now: Instant, paste: &Paste) {
        if !paste.active && paste.matched == 0 {
            self.retry_at = Some(now + Self::COOLDOWN);
        }
    }
}

// CPR is demultiplexed before decoding, including when a paste spans reads.
#[derive(Default)]
struct Paste {
    active: bool,
    matched: usize,
}

impl Paste {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push(b);
        }
    }

    fn push(&mut self, b: u8) {
        let marker = if self.active {
            b"\x1b[201~"
        } else {
            b"\x1b[200~"
        };
        if b == marker[self.matched] {
            self.matched += 1;
            if self.matched == marker.len() {
                self.active = !self.active;
                self.matched = 0;
            }
        } else {
            self.matched = usize::from(b == 27);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Pending,
    Paste,
    Cursor(u16, u16),
}

fn take_cursor(buf: &mut Vec<u8>, (w, h): (u16, u16)) -> Reply {
    fn number(s: &[u8]) -> Option<(u16, &[u8])> {
        let end = s.iter().take_while(|b| b.is_ascii_digit()).count();
        Some((
            std::str::from_utf8(&s[..end]).ok()?.parse().ok()?,
            &s[end..],
        ))
    }

    fn parse(s: &[u8]) -> Option<(u16, u16, &[u8])> {
        let (row, tail) = number(s.strip_prefix(b"\x1b[")?)?;
        let (col, tail) = number(tail.strip_prefix(b";")?)?;
        Some((col, row, tail.strip_prefix(b"R")?))
    }

    let mut paste = Paste::default();
    let mut reply = None;
    for (i, &b) in buf.iter().enumerate() {
        if !paste.active
            && reply.is_none()
            && b == 27
            && let Some((x, y, tail)) = parse(&buf[i..])
            && (1..=w).contains(&x)
            && (1..=h).contains(&y)
        {
            reply = Some((i..buf.len() - tail.len(), x - 1, y - 1));
        }
        paste.push(b);
    }
    if paste.active {
        return Reply::Paste;
    }
    if let Some((range, x, y)) = reply {
        buf.drain(range);
        Reply::Cursor(x, y)
    } else {
        Reply::Pending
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
#[test]
fn cursor_reply_can_split_without_consuming_keys() {
    use crate::Key;

    let mut buf = b"a\x1b[8;".to_vec();
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Pending);
    buf.extend_from_slice(b"1R\x1b[Db");
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Cursor(0, 7));
    assert_eq!(
        Decoder::default().feed(&buf),
        [Key::Char('a'), Key::Left, Key::Char('b')].map(TermEvent::Key)
    );
}

#[cfg(test)]
#[test]
fn cursor_reply_never_extracts_pasted_bytes() {
    let mut buf = b"\x1b[20".to_vec();
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Pending);
    buf.extend_from_slice(b"0~a\x1b[8;1Rb");
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Paste);
    buf.extend_from_slice(b"\x1b[201~");
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Pending);
    buf.extend_from_slice(b"\x1b[24;80R");
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Cursor(79, 23));
    assert_eq!(
        Decoder::default().feed(&buf),
        [TermEvent::Paste("a\x1b[8;1Rb".into())]
    );
}

#[cfg(test)]
#[test]
fn input_tracks_paste_across_reads() {
    let mut paste = Paste::default();
    paste.feed(b"\x1b[2");
    assert_eq!(paste.matched, 3);
    paste.feed(b"00~a\x1b[8;1R\x1b[201");
    assert!(paste.active);
    paste.feed(b"~");
    assert!(!paste.active);
}

#[cfg(test)]
#[test]
fn cursor_reply_rejects_coordinates_outside_the_viewport() {
    let bytes = b"\x1b[0;1R\x1b[1;0R\x1b[25;1R\x1b[1;81R\x1b[65536;1R";
    let mut buf = bytes.to_vec();
    assert_eq!(take_cursor(&mut buf, (80, 24)), Reply::Pending);
    assert_eq!(buf, bytes);
}

#[cfg(test)]
#[test]
fn cursor_timeout_skips_resize_probes_until_cooldown_expires() {
    let now = Instant::now();
    let mut probe = CursorProbe::default();
    let mut paste = Paste::default();
    assert!(probe.ready(now, &paste));
    paste.feed(b"\x1b[20");
    assert!(!probe.ready(now, &paste));
    probe.timeout(now, &paste);
    paste.feed(b"0~text");
    assert!(!probe.ready(now, &paste));
    probe.timeout(now, &paste);
    paste.feed(b"\x1b[201~");
    assert!(probe.ready(now, &paste));

    probe.timeout(now, &paste);
    for ms in [0, 16, 100, 499] {
        assert!(!probe.ready(now + Duration::from_millis(ms), &paste));
    }
    assert!(probe.ready(now + CursorProbe::COOLDOWN, &paste));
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
