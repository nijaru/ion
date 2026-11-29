use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossterm::terminal;
use rustix::event::PollFlags;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use termwiz::input::{self as term_input, InputParser};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;

mod error;
mod paste;
mod query;
mod wait;
pub use error::InputError;
use paste::{Frame as InputFrame, PasteFramer};
use query::TerminalReplyFilter;
use wait::InputWait;

/// Terminal dimensions in columns and rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub columns: u16,
    pub rows: u16,
}

/// Application-owned key codes. Crossterm remains an implementation detail of
/// the terminal substrate rather than a UI-state contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    Backspace,
    Enter,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Tab,
    BackTab,
    Delete,
    Insert,
    F(u8),
    Char(char),
    Esc,
    Other,
}

/// Modifier flags in the application-owned input vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(1 << 0);
    pub const CONTROL: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// A decoded press or repeat. Release reports are consumed at the input boundary.
/// Legacy terminals cannot distinguish auto-repeat from a fresh press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub modifiers: Modifiers,
    pub repeat: bool,
}

impl KeyEvent {
    #[must_use]
    pub const fn new(code: KeyCode, modifiers: Modifiers) -> Self {
        Self {
            code,
            modifiers,
            repeat: false,
        }
    }
}

/// Mouse input, typed at the boundary; the raw event stays private to
/// this crate. Fullscreen frontends decode scroll steps and clicks from
/// this vocabulary only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseEvent(term_input::MouseEvent);

/// The application-owned mouse vocabulary a frontend needs: wheel
/// steps and button presses with their cell position. Coordinates are
/// 0-based cell (column, row) in the terminal viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
    Press(u8),
    Release(u8),
    Move,
}

impl MouseEvent {
    /// What happened, in frontend terms.
    #[must_use]
    pub fn kind(&self) -> MouseKind {
        use term_input::MouseButtons as Button;
        let buttons = &self.0.mouse_buttons;
        if buttons.contains(Button::VERT_WHEEL) {
            return if buttons.contains(Button::WHEEL_POSITIVE) {
                MouseKind::ScrollUp
            } else {
                MouseKind::ScrollDown
            };
        }
        if buttons.contains(Button::HORZ_WHEEL) {
            return if buttons.contains(Button::WHEEL_POSITIVE) {
                MouseKind::ScrollRight
            } else {
                MouseKind::ScrollLeft
            };
        }
        if buttons.contains(Button::LEFT) {
            MouseKind::Press(0)
        } else if buttons.contains(Button::RIGHT) {
            MouseKind::Press(1)
        } else if buttons.contains(Button::MIDDLE) {
            MouseKind::Press(2)
        } else {
            MouseKind::Move
        }
    }

    /// 0-based cell column of the event.
    #[must_use]
    pub fn column(&self) -> u16 {
        self.0.x.saturating_sub(1)
    }

    /// 0-based cell row of the event.
    #[must_use]
    pub fn row(&self) -> u16 {
        self.0.y.saturating_sub(1)
    }
}

/// Input consumed by a terminal frontend. Stream end is `None`, not an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(KeyEvent),
    Paste(String),
    Rejected(InputError),
    Mouse(MouseEvent),
    Resize(Size),
    /// The neutral color snapshot or its refresh-needed status changed.
    ColorsChanged,
    /// An external SIGTSTP was received while the frontend owns the terminal.
    SuspendRequested,
}

#[derive(Debug)]
struct ReaderReturn {
    file: File,
    unsent: Option<io::Result<Vec<u8>>>,
}

#[derive(Debug)]
struct Reader {
    thread: JoinHandle<ReaderReturn>,
    wake: UnixStream,
    stop: Arc<AtomicBool>,
}

impl Reader {
    fn spawn(file: File, sender: mpsc::Sender<io::Result<Vec<u8>>>) -> io::Result<Self> {
        let (wake, wait) = UnixStream::pair()?;
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("ion-terminal-input".into())
            .spawn(move || {
                let unsent = read_chunks(&file, &wait, sender, &reader_stop);
                ReaderReturn { file, unsent }
            })?;
        Ok(Self { thread, wake, stop })
    }

    fn join(self) -> io::Result<ReaderReturn> {
        self.stop.store(true, Ordering::Release);
        // Closing the peer wakes the readiness wait even if it hasn't started yet.
        // The flag also stops a reader waiting on the bounded channel instead.
        drop(self.wake);
        self.thread
            .join()
            .map_err(|_| io::Error::other("terminal reader panicked"))
    }
}

/// The single terminal input reader for a live frontend.
#[derive(Debug)]
pub(crate) struct InputStream {
    reader: Option<Reader>,
    file: Option<File>,
    unsent: Option<io::Result<Vec<u8>>>,
    chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    resize: Signal,
    parser: InputParser,
    utf8: Vec<u8>,
    paste: PasteFramer,
    replies: TerminalReplyFilter,
    pending: VecDeque<InputEvent>,
    escape_deadline: Option<tokio::time::Instant>,
    eof: bool,
    escape_grace: Duration,
}

impl InputStream {
    pub(crate) fn new() -> io::Result<Self> {
        let resize = signal(SignalKind::window_change())?;
        // A separate open file description keeps O_NONBLOCK off stdout and
        // the caller's stdin.
        let stdin = File::open("/dev/tty")?;
        let original_flags = fcntl_getfl(stdin.as_fd())?;
        fcntl_setfl(stdin.as_fd(), original_flags | OFlags::NONBLOCK)?;
        let (sender, chunks) = mpsc::channel(32);
        let reader = Reader::spawn(stdin, sender)?;
        let remote =
            std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
        Ok(Self {
            reader: Some(reader),
            file: None,
            unsent: None,
            chunks,
            resize,
            parser: InputParser::new(),
            utf8: Vec::new(),
            paste: PasteFramer::default(),
            replies: TerminalReplyFilter::default(),
            pending: VecDeque::new(),
            escape_deadline: None,
            eof: false,
            escape_grace: Duration::from_millis(if remote { 100 } else { 10 }),
        })
    }

    /// Join the reader before releasing or quarantining input custody.
    pub(crate) fn suspend(&mut self) -> io::Result<()> {
        if let Some(reader) = self.reader.take() {
            let returned = reader.join()?;
            self.file = Some(returned.file);
            self.unsent = returned.unsent;
        }
        Ok(())
    }

    pub(crate) fn resume(&mut self) -> io::Result<()> {
        self.replies.end_mode_capture();
        let Some(file) = self.file.take() else {
            return Ok(());
        };
        while let Ok(chunk) = self.chunks.try_recv() {
            self.parse(&chunk?, true);
        }
        if let Some(chunk) = self.unsent.take() {
            self.parse(&chunk?, true);
        }
        let (sender, chunks) = mpsc::channel(32);
        self.reader = Some(Reader::spawn(file, sender)?);
        self.chunks = chunks;
        Ok(())
    }

    pub(crate) fn discard_for_credentials(&mut self) -> io::Result<()> {
        debug_assert!(self.reader.is_none());
        self.pending.clear();
        self.parser = InputParser::new();
        self.utf8.clear();
        self.paste.quarantine();
        // Keep protocol framing and observations: a delayed terminal reply
        // must not become secret input, and quarantine is not a scheme change.
        self.replies.quarantine();
        self.escape_deadline = None;
        let mut error = None;
        while let Ok(chunk) = self.chunks.try_recv() {
            match chunk {
                Ok(bytes) => self.discard_secret_chunk(&bytes),
                Err(failure) => {
                    error.get_or_insert(failure);
                }
            }
        }
        if let Some(chunk) = self.unsent.take() {
            match chunk {
                Ok(bytes) => self.discard_secret_chunk(&bytes),
                Err(failure) => {
                    error.get_or_insert(failure);
                }
            }
        }
        // Discard key prefixes gathered while draining too; only positively
        // identified protocol framing may cross the credential boundary.
        self.replies.quarantine();
        error.map_or(Ok(()), Err)
    }

    /// Quarantine both decoded/read-ahead input and bytes still in the kernel.
    /// Keep the terminal raw throughout; secret entry must never enable echo.
    pub(crate) fn quarantine(&mut self) -> io::Result<()> {
        self.suspend()?;
        self.discard_for_credentials()?;
        // Drain a bounded snapshot rather than flushing blindly: a queued
        // closing marker must reach the framer, never erase its discard boundary.
        let mut remaining = rustix::io::ioctl_fionread(
            self.file
                .as_ref()
                .ok_or_else(|| io::Error::other("terminal input custody is unavailable"))?,
        )?;
        let mut buffer = [0u8; 8192];
        while remaining > 0 {
            let count = usize::try_from(remaining.min(buffer.len() as u64))
                .map_err(|_| io::Error::other("terminal input size overflow"))?;
            let mut file = self
                .file
                .as_ref()
                .ok_or_else(|| io::Error::other("terminal input custody is unavailable"))?;
            match file.read(&mut buffer[..count]) {
                Ok(0) => break,
                Ok(count) => {
                    remaining = remaining.saturating_sub(count as u64);
                    self.discard_secret_chunk(&buffer[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        self.replies.quarantine();
        self.resume()
    }

    pub(crate) fn secret_paste_is_open(&self) -> bool {
        self.paste.is_open()
    }

    /// Settle a rejected streamed paste before a caller negotiates replies or
    /// resumes its composer. No payload or suffix becomes a decoded event.
    pub(crate) async fn settle_secret_paste(&mut self) -> io::Result<()> {
        self.paste.quarantine();
        while self.paste.is_open() {
            let chunk = self.chunks.recv().await.ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "secret paste input ended")
            })??;
            self.discard_secret_chunk(&chunk);
        }
        Ok(())
    }

    fn discard_secret_chunk(&mut self, bytes: &[u8]) {
        self.replies.end_mode_capture();
        for frame in self.paste.feed(bytes) {
            match frame {
                InputFrame::Bytes(bytes) => {
                    // Observe protocol outside literal paste, but discard all
                    // decoded input/events at this credential custody boundary.
                    self.replies.feed(&bytes, false, false);
                }
                InputFrame::PasteStart => self.replies.paste_boundary(),
                InputFrame::Paste(_) | InputFrame::Rejected(_) => {}
            }
        }
        self.paste.quarantine();
    }

    pub(crate) fn colors(&self) -> crate::TerminalColors {
        self.replies.colors
    }

    pub(crate) fn colors_need_refresh(&self) -> bool {
        self.replies.colors_need_refresh()
    }

    pub(crate) fn reacquire_observations(&mut self) {
        self.replies.reacquire();
    }

    pub(crate) fn begin_color_probe(&mut self, query_mode: bool) -> bool {
        self.replies.begin_color_probe(query_mode)
    }

    pub(crate) async fn visual_observations(
        &mut self,
        appearance: bool,
        graphemes: bool,
    ) -> io::Result<(Option<u8>, Option<u8>)> {
        // DA1 is untagged: a keyboard query can have completed on flags while
        // its DA1 is still in flight. Do not mistake that old reply for a color
        // fence. All eighteen replies settle early; otherwise use one 100ms
        // absolute budget, including the optional DECRQM observation.
        self.await_reply(
            |replies| {
                (replies.color_probe_complete(appearance)
                    && (!graphemes || replies.grapheme_mode.value.is_some()))
                .then_some(())
            },
            false,
            Duration::from_millis(100),
        )
        .await?;
        self.replies.finish_color_probe();
        Ok((
            self.replies.appearance_mode.value.filter(|_| appearance),
            self.replies.grapheme_mode.value.filter(|_| graphemes),
        ))
    }

    pub(crate) fn begin_grapheme_probe(&mut self) -> bool {
        self.replies.grapheme_mode.begin()
    }

    pub(crate) async fn grapheme_observation(&mut self) -> io::Result<Option<u8>> {
        self.await_reply(
            |replies| replies.grapheme_mode.value,
            false,
            Duration::from_millis(100),
        )
        .await?;
        self.replies.grapheme_mode.end();
        Ok(self.replies.grapheme_mode.value)
    }

    pub(crate) fn begin_surface_probe(&mut self) -> bool {
        self.replies.surface_mode.begin()
    }

    pub(crate) async fn surface_observation(&mut self) -> io::Result<Option<u8>> {
        self.await_reply(
            |replies| replies.surface_mode.value,
            false,
            Duration::from_millis(100),
        )
        .await?;
        self.replies.surface_mode.end();
        Ok(self.replies.surface_mode.value)
    }

    pub(crate) async fn keyboard_support(&mut self) -> io::Result<Option<bool>> {
        self.replies.end_mode_capture();
        self.replies.keyboard = None;
        let (support, _) = self
            .await_reply(
                |replies| replies.keyboard.take(),
                false,
                Duration::from_millis(500),
            )
            .await?;
        Ok(support)
    }

    /// Already pending SIGWINCH is represented by the next size snapshot.
    /// Notifications after that snapshot invalidate a primary CPR query.
    pub(crate) fn take_resize_notifications(&mut self) -> bool {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        // Tokio coalesces pending notifications. Take one snapshot rather
        // than draining a signal storm before the bounded query can begin.
        matches!(
            self.resize.poll_recv(&mut context),
            std::task::Poll::Ready(Some(()))
        )
    }

    pub(crate) async fn cursor_position(&mut self) -> io::Result<Option<(u16, u16)>> {
        self.replies.end_mode_capture();
        self.replies.cursor = None;
        let (result, resized) = self
            .await_reply(
                |replies| replies.cursor.take(),
                true,
                Duration::from_millis(500),
            )
            .await?;
        let cursor = result.ok_or_else(|| {
            io::Error::new(io::ErrorKind::TimedOut, "terminal cursor query timed out")
        })?;
        Ok((!resized).then_some(cursor))
    }

    async fn await_reply<T>(
        &mut self,
        reply: impl Fn(&mut TerminalReplyFilter) -> Option<T>,
        cursor_query: bool,
        timeout: Duration,
    ) -> io::Result<(Option<T>, bool)> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut resized = false;
        loop {
            self.expire_replies();
            let now = tokio::time::Instant::now();
            if now >= deadline {
                self.replies.end_mode_capture();
                if self.escape_deadline.is_some_and(|escape| now >= escape) {
                    self.parse(&[], false);
                }
                return Ok((None, resized));
            }
            if let Some(value) = reply(&mut self.replies) {
                return Ok((Some(value), resized));
            }
            if self.escape_deadline.is_some_and(|escape| now >= escape) {
                self.parse_for_query(&[], false, cursor_query);
                continue;
            }
            let escape_deadline = self.escape_deadline;
            let reply_deadline = self.replies.reply_deadline();
            let chunk = tokio::select! {
                biased;
                _ = self.resize.recv(), if cursor_query => {
                    // Retain the in-flight query until its one reply arrives.
                    // Starting another query now could consume the old reply
                    // as evidence for the newer geometry.
                    resized = true;
                    continue;
                },
                chunk = self.chunks.recv() => chunk,
                () = tokio::time::sleep_until(deadline) => continue,
                () = wait_deadline(escape_deadline) => continue,
                () = wait_deadline(reply_deadline) => continue,
            };
            match chunk {
                Some(Ok(bytes)) => {
                    if tokio::time::Instant::now() >= deadline {
                        // Receive has transferred custody; preserve late type-ahead
                        // through ordinary intake, never as an accepted query reply.
                        self.replies.end_mode_capture();
                        self.parse(&bytes, true);
                        return Ok((None, resized));
                    }
                    self.parse_for_query(&bytes, true, cursor_query);
                }
                Some(Err(error)) => return Err(error),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "terminal input ended during query",
                    ));
                }
            }
        }
    }

    /// Read the next decoded event, preserving stream termination and I/O
    /// errors for the owning runtime to handle explicitly.
    pub(crate) async fn next(&mut self) -> Option<io::Result<InputEvent>> {
        // Exclusive ordinary intake means a previously borrowed color probe
        // was cancelled. Its outstanding DECRQM is no longer fresh authority.
        self.replies.end_mode_capture();
        loop {
            self.expire_replies();
            if let Some(event) = self.pending.pop_front() {
                return Some(Ok(event));
            }
            if self.eof {
                return None;
            }
            let escape_deadline = self.escape_deadline;
            let reply_deadline = self.replies.reply_deadline();
            tokio::select! {
                result = self.chunks.recv() => match result {
                    None => {
                        self.eof = true;
                        self.parse(&[], false);
                        let frames = self.replies.finish();
                        self.parse_reply_frames(frames, false);
                        if !self.utf8.is_empty() {
                            self.utf8.clear();
                            self.pending.push_back(InputEvent::Rejected(InputError::InvalidUtf8));
                        }
                        if let Some(error) = self.paste.finish() {
                            self.pending.push_back(InputEvent::Rejected(error));
                        }
                    }
                    Some(Ok(bytes)) => self.parse(&bytes, true),
                    Some(Err(error)) => return Some(Err(error)),
                },
                resize = self.resize.recv() => {
                    if resize.is_none() {
                        return Some(Err(io::Error::other("terminal resize signal closed")));
                    }
                    match terminal::size() {
                        Ok((columns, rows)) => return Some(Ok(InputEvent::Resize(Size { columns, rows }))),
                        Err(error) => return Some(Err(error)),
                    }
                },
                () = wait_deadline(escape_deadline) => self.parse(&[], false),
                () = wait_deadline(reply_deadline) => self.expire_replies(),
            }
        }
    }

    fn parse(&mut self, bytes: &[u8], maybe_more: bool) {
        self.parse_for_query(bytes, maybe_more, false);
    }

    fn parse_for_query(&mut self, bytes: &[u8], maybe_more: bool, cursor_query: bool) {
        for frame in self.paste.feed(bytes) {
            match frame {
                InputFrame::Bytes(bytes) => self.parse_keys(&bytes, maybe_more, cursor_query),
                InputFrame::PasteStart => {
                    self.parse_keys(&[], false, cursor_query);
                    self.replies.paste_boundary();
                }
                InputFrame::Paste(text) => {
                    self.parse_keys(&[], false, cursor_query);
                    self.pending.push_back(InputEvent::Paste(text));
                }
                InputFrame::Rejected(error) => {
                    self.parse_keys(&[], false, cursor_query);
                    self.pending.push_back(InputEvent::Rejected(error));
                }
            }
        }
        if !maybe_more {
            let prefix = self.paste.flush_prefix();
            self.parse_keys(&prefix, false, cursor_query);
        }
        self.escape_deadline = maybe_more.then(|| tokio::time::Instant::now() + self.escape_grace);
    }

    fn expire_replies(&mut self) {
        let frames = self.replies.expire(tokio::time::Instant::now());
        self.parse_reply_frames(frames, false);
    }

    fn parse_keys(&mut self, bytes: &[u8], maybe_more: bool, cursor_query: bool) {
        let frames = self.replies.feed(bytes, !maybe_more, cursor_query);
        self.parse_reply_frames(frames, maybe_more);
        if !maybe_more {
            self.parse_key_bytes(&[], false);
        }
    }

    fn parse_reply_frames(&mut self, frames: Vec<query::KeyFrame>, maybe_more: bool) {
        for frame in frames {
            match frame {
                query::KeyFrame::Bytes(bytes) => self.parse_key_bytes(&bytes, maybe_more),
                query::KeyFrame::Boundary => self.parse_key_bytes(&[], false),
                query::KeyFrame::Key {
                    bytes,
                    modifiers,
                    repeat,
                } => {
                    self.parse_key_bytes(&[], false);
                    if !self.utf8.is_empty() {
                        self.utf8.clear();
                        self.pending
                            .push_back(InputEvent::Rejected(InputError::InvalidUtf8));
                    }
                    let events = self.parser.parse_as_vec(&bytes, false);
                    if let [event] = events.as_slice()
                        && let Some(InputEvent::Key(mut key)) = Self::decode(event.clone())
                    {
                        key.modifiers = modifiers;
                        if key.code == KeyCode::Tab && modifiers.contains(Modifiers::SHIFT) {
                            key.code = KeyCode::BackTab;
                        }
                        key.repeat = repeat;
                        self.pending.push_back(InputEvent::Key(key));
                    }
                }
                query::KeyFrame::ColorsChanged => {
                    if self.pending.back() != Some(&InputEvent::ColorsChanged) {
                        self.pending.push_back(InputEvent::ColorsChanged);
                    }
                }
                query::KeyFrame::Rejected(error) => {
                    self.pending.push_back(InputEvent::Rejected(error))
                }
            }
        }
    }

    fn parse_key_bytes(&mut self, bytes: &[u8], maybe_more: bool) {
        let mut joined = std::mem::take(&mut self.utf8);
        let mut remaining = if joined.is_empty() {
            bytes
        } else {
            joined.extend_from_slice(bytes);
            joined.as_slice()
        };
        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(_) => {
                    self.decode_key_bytes(remaining, maybe_more);
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    self.decode_key_bytes(&remaining[..valid], maybe_more);
                    if let Some(invalid) = error.error_len() {
                        self.decode_key_bytes(&[], false);
                        self.pending
                            .push_back(InputEvent::Rejected(InputError::InvalidUtf8));
                        remaining = &remaining[valid + invalid..];
                    } else {
                        self.utf8.extend_from_slice(&remaining[valid..]);
                        break;
                    }
                }
            }
        }
        if !maybe_more {
            self.decode_key_bytes(&[], false);
        }
    }

    fn decode_key_bytes(&mut self, bytes: &[u8], maybe_more: bool) {
        let mut emit = |event| {
            if let Some(decoded) = Self::decode(event) {
                self.pending.push_back(decoded);
            }
        };
        // Termwiz aliases raw LF and CR to Enter. Preserve legacy Ctrl-J
        // using its CSI-u spelling before that distinction is lost. Paste
        // bodies and terminal replies are already handled by the framers.
        let mut segments = bytes.split(|byte| *byte == b'\n').peekable();
        while let Some(segment) = segments.next() {
            let followed_by_lf = segments.peek().is_some();
            self.parser
                .parse(segment, &mut emit, followed_by_lf || maybe_more);
            if followed_by_lf {
                self.parser.parse(b"\x1b[106;5u", &mut emit, true);
            }
        }
    }

    fn decode(event: term_input::InputEvent) -> Option<InputEvent> {
        match event {
            term_input::InputEvent::Key(key) => {
                let modifiers = decode_modifiers(key.modifiers);
                let code = if key.key == term_input::KeyCode::Tab
                    && modifiers.contains(Modifiers::SHIFT)
                {
                    KeyCode::BackTab
                } else {
                    decode_code(key.key)
                };
                Some(InputEvent::Key(KeyEvent::new(code, modifiers)))
            }
            // Paste openers never reach this decoder: the bounded framer owns
            // them, and removed replies cannot bridge key sequence boundaries.
            term_input::InputEvent::Paste(_) => None,
            term_input::InputEvent::Mouse(mouse) => Some(InputEvent::Mouse(MouseEvent(mouse))),
            term_input::InputEvent::Resized { cols, rows } => Some(InputEvent::Resize(Size {
                columns: cols.try_into().unwrap_or(u16::MAX),
                rows: rows.try_into().unwrap_or(u16::MAX),
            })),
            term_input::InputEvent::PixelMouse(_) | term_input::InputEvent::Wake => None,
        }
    }
}

async fn wait_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl Drop for InputStream {
    fn drop(&mut self) {
        let _ = self.suspend();
    }
}

fn read_chunks(
    file: &File,
    wake: &UnixStream,
    sender: mpsc::Sender<io::Result<Vec<u8>>>,
    stop: &AtomicBool,
) -> Option<io::Result<Vec<u8>>> {
    let mut buffer = [0u8; 8192];
    let mut wait = match InputWait::new(file.as_fd(), wake.as_fd()) {
        Ok(wait) => wait,
        Err(error) => return send_chunk(&sender, Err(error.into()), stop).err(),
    };
    while !stop.load(Ordering::Acquire) {
        let readiness = match wait.ready() {
            Ok(Some(flags)) if !stop.load(Ordering::Acquire) => flags,
            Ok(_) => break,
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return send_chunk(&sender, Err(error.into()), stop).err(),
        };
        match rustix::io::read(file, &mut buffer) {
            Ok(0) => break,
            Ok(size) => {
                if let Err(unsent) = send_chunk(&sender, Ok(buffer[..size].to_vec()), stop) {
                    return Some(unsent);
                }
            }
            // Job-control signals can interrupt a background read before `fg`
            // restores the foreground group. No bytes were consumed on EINTR.
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::AGAIN) if readiness.contains(PollFlags::HUP) => break,
            Err(rustix::io::Errno::AGAIN) if !readiness.contains(PollFlags::ERR) => continue,
            Err(rustix::io::Errno::AGAIN) => {
                return send_chunk(&sender, Err(rustix::io::Errno::IO.into()), stop).err();
            }
            Err(error) => {
                return send_chunk(&sender, Err(error.into()), stop).err();
            }
        }
    }
    None
}

fn send_chunk(
    sender: &mpsc::Sender<io::Result<Vec<u8>>>,
    mut item: io::Result<Vec<u8>>,
    stop: &AtomicBool,
) -> Result<(), io::Result<Vec<u8>>> {
    loop {
        match sender.try_send(item) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(unsent)) => return Err(unsent),
            Err(mpsc::error::TrySendError::Full(unsent)) => item = unsent,
        }
        if stop.load(Ordering::Acquire) {
            return Err(item);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn decode_code(code: term_input::KeyCode) -> KeyCode {
    // Termwiz emits Char for CSI-u ASCII controls, but named keys for legacy
    // encodings. Both represent the same editing/navigation keys.
    match code {
        term_input::KeyCode::Backspace | term_input::KeyCode::Char('\x08' | '\x7f') => {
            KeyCode::Backspace
        }
        term_input::KeyCode::Enter | term_input::KeyCode::Char('\r') => KeyCode::Enter,
        term_input::KeyCode::LeftArrow => KeyCode::Left,
        term_input::KeyCode::RightArrow => KeyCode::Right,
        term_input::KeyCode::UpArrow => KeyCode::Up,
        term_input::KeyCode::DownArrow => KeyCode::Down,
        term_input::KeyCode::Home => KeyCode::Home,
        term_input::KeyCode::End => KeyCode::End,
        term_input::KeyCode::PageUp => KeyCode::PageUp,
        term_input::KeyCode::PageDown => KeyCode::PageDown,
        term_input::KeyCode::Tab | term_input::KeyCode::Char('\t') => KeyCode::Tab,
        term_input::KeyCode::Delete => KeyCode::Delete,
        term_input::KeyCode::Insert => KeyCode::Insert,
        term_input::KeyCode::Function(number) => KeyCode::F(number),
        term_input::KeyCode::Escape | term_input::KeyCode::Char('\x1b') => KeyCode::Esc,
        term_input::KeyCode::Char(ch) => KeyCode::Char(ch),
        _ => KeyCode::Other,
    }
}

fn decode_modifiers(modifiers: term_input::Modifiers) -> Modifiers {
    let mut decoded = Modifiers::NONE;
    if modifiers.contains(term_input::Modifiers::SHIFT) {
        decoded |= Modifiers::SHIFT;
    }
    if modifiers.contains(term_input::Modifiers::CTRL) {
        decoded |= Modifiers::CONTROL;
    }
    if modifiers.contains(term_input::Modifiers::ALT) {
        decoded |= Modifiers::ALT;
    }
    decoded
}

#[cfg(test)]
mod colors_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn stream(chunks: mpsc::Receiver<io::Result<Vec<u8>>>) -> InputStream {
        InputStream {
            reader: None,
            file: None,
            unsent: None,
            chunks,
            resize: signal(SignalKind::window_change()).unwrap(),
            parser: InputParser::new(),
            utf8: Vec::new(),
            paste: PasteFramer::default(),
            replies: TerminalReplyFilter::default(),
            pending: VecDeque::new(),
            escape_deadline: None,
            eof: false,
            escape_grace: Duration::from_millis(100),
        }
    }

    #[tokio::test]
    async fn idle_reader_joins_without_input_and_restarts_on_the_same_descriptor() {
        use std::io::Write;
        use std::os::fd::OwnedFd;

        let (mut source, input) = UnixStream::pair().unwrap();
        input.set_nonblocking(true).unwrap();
        let file = File::from(OwnedFd::from(input));
        let (sender, mut chunks) = mpsc::channel(1);
        let reader = Reader::spawn(file, sender).unwrap();
        source.write_all(b"before").unwrap();
        assert_eq!(chunks.recv().await.unwrap().unwrap(), b"before");

        // Keep the source open and quiet. Only the reader's wake peer closes.
        let joined = tokio::task::spawn_blocking(move || reader.join());
        let ReaderReturn { file, unsent } = tokio::time::timeout(Duration::from_secs(2), joined)
            .await
            .expect("idle reader did not wake")
            .unwrap()
            .unwrap();
        assert!(unsent.is_none());
        assert!(chunks.recv().await.is_none());

        let (sender, mut chunks) = mpsc::channel(1);
        let reader = Reader::spawn(file, sender).unwrap();
        source.write_all(b"after").unwrap();
        drop(source);
        assert_eq!(chunks.recv().await.unwrap().unwrap(), b"after");
        assert!(chunks.recv().await.is_none());
        assert!(reader.join().unwrap().unsent.is_none());
    }

    #[tokio::test]
    async fn enhanced_key_release_reports_never_become_keyboard_input() {
        for release in [b"\x1b[99;5:3u".as_slice(), b"\x1b[1;5:3D", b"\x1b[5;1:3~"] {
            let (_sender, chunks) = mpsc::channel(4);
            let mut input = stream(chunks);
            for byte in release {
                input.parse(&[*byte], true);
            }
            input.parse(b"z", false);
            assert_eq!(
                input.pending,
                VecDeque::from([InputEvent::Key(KeyEvent::new(
                    KeyCode::Char('z'),
                    Modifiers::NONE,
                ))]),
                "release report {release:?}",
            );
        }
    }

    #[tokio::test]
    async fn enhanced_keys_keep_event_type_and_identity_across_chunk_boundaries() {
        for (sequence, code, modifiers, repeat) in [
            (
                b"\x1b[99;5:1u".as_slice(),
                KeyCode::Char('c'),
                Modifiers::CONTROL,
                false,
            ),
            (
                b"\x1b[99;5:2u",
                KeyCode::Char('c'),
                Modifiers::CONTROL,
                true,
            ),
            (
                b"\x1b[99;197:2u",
                KeyCode::Char('c'),
                Modifiers::CONTROL,
                true,
            ),
            (b"\x1b[27;1:2u", KeyCode::Esc, Modifiers::NONE, true),
            (b"\x1b[9;2:2u", KeyCode::BackTab, Modifiers::SHIFT, true),
            (b"\x1b[13;3:1u", KeyCode::Enter, Modifiers::ALT, false),
            (b"\x1b[1;1:2D", KeyCode::Left, Modifiers::NONE, true),
            (b"\x1b[1;5:2A", KeyCode::Up, Modifiers::CONTROL, true),
            (b"\x1b[1;2:2H", KeyCode::Home, Modifiers::SHIFT, true),
            (b"\x1b[1;1:2F", KeyCode::End, Modifiers::NONE, true),
            (b"\x1b[5;1:2~", KeyCode::PageUp, Modifiers::NONE, true),
            (b"\x1b[6;1:2~", KeyCode::PageDown, Modifiers::NONE, true),
            (b"\x1b[1;1:2P", KeyCode::F(1), Modifiers::NONE, true),
            (b"\x1b[13;1:2~", KeyCode::F(3), Modifiers::NONE, true),
        ] {
            for split in 0..=sequence.len() {
                let (_sender, chunks) = mpsc::channel(4);
                let mut input = stream(chunks);
                input.parse(b"x", false);
                input.parse(&sequence[..split], true);
                input.parse(&sequence[split..], false);
                input.parse(b"z", false);
                assert_eq!(
                    input.pending,
                    VecDeque::from([
                        InputEvent::Key(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE)),
                        InputEvent::Key(KeyEvent {
                            code,
                            modifiers,
                            repeat
                        }),
                        InputEvent::Key(KeyEvent::new(KeyCode::Char('z'), Modifiers::NONE)),
                    ]),
                    "sequence {sequence:?}, split {split}"
                );
            }
        }
    }

    #[tokio::test]
    async fn unsupported_event_reports_are_inert_and_oversized_reports_recover() {
        for sequence in [
            b"\x1b[99;5:0u".as_slice(),
            b"\x1b[99;5:4u",
            b"\x1b[99;5:2:1u",
            b"\x1b[99;13:2u", // Ctrl-Super-C must not alias Ctrl-C.
            b"\x1b[99;0:2u",
            b"\x1b[99;257:2u",
            b"\x1b[999999;1:2u",
        ] {
            let (_sender, chunks) = mpsc::channel(4);
            let mut input = stream(chunks);
            input.parse(sequence, false);
            input.parse(b"z", false);
            assert_eq!(
                input.pending,
                VecDeque::from([InputEvent::Key(KeyEvent::new(
                    KeyCode::Char('z'),
                    Modifiers::NONE,
                ))]),
                "unsupported event {sequence:?}"
            );
        }
        let (_sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        input.parse(b"\x1b[99;5:", true);
        input.parse(&vec![b'2'; 512], true);
        input.parse(b"uz", false);
        assert_eq!(
            input.pending,
            VecDeque::from([
                InputEvent::Rejected(InputError::TerminalReplyTooLarge),
                InputEvent::Key(KeyEvent::new(KeyCode::Char('z'), Modifiers::NONE)),
            ])
        );
    }

    #[tokio::test]
    async fn enhanced_event_identity_cannot_start_the_legacy_paste_parser() {
        let (_sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        input.parse(b"\x1b[200;1:2~z", false);
        input.parse(b"\x1b[99;5:1u", false);
        assert_eq!(
            input.pending,
            VecDeque::from([
                InputEvent::Key(KeyEvent::new(KeyCode::Char('z'), Modifiers::NONE)),
                InputEvent::Key(KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL)),
            ])
        );
    }

    #[tokio::test]
    async fn partial_event_reports_keep_custody_before_the_event_colon_arrives() {
        for timeout in [false, true] {
            let (_sender, chunks) = mpsc::channel(4);
            let mut input = stream(chunks);
            input.parse(b"\x1b[99;5", true);
            let mut expected = VecDeque::new();
            if timeout {
                let frames = input
                    .replies
                    .expire(tokio::time::Instant::now() + Duration::from_millis(101));
                input.parse_reply_frames(frames, false);
                expected.push_back(InputEvent::Rejected(InputError::IncompleteTerminalReply));
            }
            input.parse(&[], false); // Escape grace is not permission to replay a CSI prefix.
            input.parse(b":3uz", false);
            expected.push_back(InputEvent::Key(KeyEvent::new(
                KeyCode::Char('z'),
                Modifiers::NONE,
            )));
            assert_eq!(input.pending, expected, "reply deadline expired: {timeout}");
        }
    }

    #[tokio::test]
    async fn event_reports_do_not_parse_inside_paste_or_reorder_incomplete_text() {
        let (_sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        input.parse(b"\x1b[200~\x1b[99;5:3u\x1b[201~", false);
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Paste("\x1b[99;5:3u".into()))
        );
        input.parse(&[0xc3], true);
        input.parse(b"\x1b[99;5:2uz", false);
        assert_eq!(
            input.pending,
            VecDeque::from([
                InputEvent::Rejected(InputError::InvalidUtf8),
                InputEvent::Key(KeyEvent {
                    repeat: true,
                    ..KeyEvent::new(KeyCode::Char('c'), Modifiers::CONTROL)
                }),
                InputEvent::Key(KeyEvent::new(KeyCode::Char('z'), Modifiers::NONE)),
            ])
        );
    }

    #[tokio::test]
    async fn queries_preserve_typeahead_and_cancel_without_filtering_keys() {
        let (sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        sender.send(Ok(b"early\x1b[?1u".to_vec())).await.unwrap();
        assert_eq!(input.keyboard_support().await.unwrap(), Some(true));
        sender.send(Ok(b"later\x1b[2;3R".to_vec())).await.unwrap();
        assert_eq!(input.cursor_position().await.unwrap(), Some((2, 1)));
        assert_eq!(input.pending.len(), "earlylater".len());
        input.pending.clear();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), input.cursor_position())
                .await
                .is_err()
        );
        sender.send(Ok(b"\x1b[1;2R".to_vec())).await.unwrap();
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            InputEvent::Key(KeyEvent::new(KeyCode::F(3), Modifiers::SHIFT))
        );
        assert_eq!(input.keyboard_support().await.unwrap(), None);
    }

    #[tokio::test]
    async fn resized_cursor_query_joins_its_reply_and_preserves_typeahead() {
        use std::future::Future;
        use std::task::{Context, Waker};

        let (sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        // A dedicated signal isolates this query from parallel SIGWINCH tests.
        input.resize = signal(SignalKind::user_defined1()).unwrap();
        sender.send(Ok(b"typed".to_vec())).await.unwrap();
        let mut query = Box::pin(input.cursor_position());
        assert!(
            query
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(
            std::process::Command::new("kill")
                .args(["-USR1", &std::process::id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut query)
                .await
                .is_err()
        );
        sender.send(Ok(b"\x1b[2;3R".to_vec())).await.unwrap();
        assert_eq!(query.await.unwrap(), None);
        // The consumed reply cannot satisfy a subsequent geometry query.
        sender.send(Ok(b"\x1b[3;4R".to_vec())).await.unwrap();
        assert_eq!(input.cursor_position().await.unwrap(), Some((3, 2)));
        assert_eq!(input.pending.len(), 5);
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            InputEvent::Key(KeyEvent::new(KeyCode::Char('t'), Modifiers::NONE))
        );
    }

    #[tokio::test]
    async fn late_ready_reply_cannot_extend_the_absolute_query_deadline() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        let mut query = Box::pin(input.keyboard_support());
        let mut context = Context::from_waker(Waker::noop());
        assert!(query.as_mut().poll(&mut context).is_pending());
        // Deliberately stop polling, as a synchronous frontend operation can.
        std::thread::sleep(Duration::from_millis(550));
        sender.try_send(Ok(b"late\x1b[?1u".to_vec())).unwrap();
        assert!(matches!(
            query.as_mut().poll(&mut context),
            Poll::Ready(Ok(None))
        ));
        drop(query);
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            InputEvent::Key(KeyEvent::new(KeyCode::Char('l'), Modifiers::NONE))
        );
    }

    #[tokio::test]
    async fn delayed_paste_marker_and_unterminated_input_never_become_keys() {
        let (sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        sender.send(Ok(b"\x1b[200".to_vec())).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), input.next())
                .await
                .is_err()
        );
        sender.send(Ok(b"~body\r\x1b[201~".to_vec())).await.unwrap();
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            InputEvent::Paste("body\r".into())
        );
        sender
            .send(Ok(b"\x1b[200~unfinished".to_vec()))
            .await
            .unwrap();
        drop(sender);
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            InputEvent::Rejected(InputError::IncompletePaste)
        );
        assert!(input.next().await.is_none());
    }

    #[tokio::test]
    async fn paste_is_bounded_validated_and_literal_before_reply_parsing() {
        let (_sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        for bytes in [
            b"\x1b[20".as_slice(),
            b"0~a\x1b[?1u",
            b"\xe9\x81",
            b"\x93\x1b[201",
            b"~z",
        ] {
            input.parse(bytes, true);
        }
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Paste("a\x1b[?1u道".into()))
        );
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Key(KeyEvent::new(
                KeyCode::Char('z'),
                Modifiers::NONE
            )))
        );
        // A removed reply must not join two key fragments into a new paste
        // opener downstream of the bounded framer.
        input.parse(b"\x1b[\x1b[?1u200~\xff\x1b[201~", false);
        assert!(
            input
                .pending
                .iter()
                .all(|event| !matches!(event, InputEvent::Paste(_)))
        );
        assert!(
            input
                .pending
                .contains(&InputEvent::Rejected(InputError::InvalidUtf8))
        );
        input.parse(b"\x1b[20\x1b[?1u0~\xff\x1b[201~", false);
        assert!(
            input
                .pending
                .iter()
                .all(|event| !matches!(event, InputEvent::Paste(_)))
        );
        input.pending.clear();
        input.parse(b"\x1b[200~\xff\x1b[201~", false);
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Rejected(InputError::InvalidPasteUtf8))
        );
        input.parse(b"\x1b[200~", true);
        input.parse(&vec![b'x'; paste::MAX_PASTE_BYTES + 1], true);
        input.parse(b"more discarded\x1b[201~k", false);
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Rejected(InputError::PasteTooLarge))
        );
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Key(KeyEvent::new(
                KeyCode::Char('k'),
                Modifiers::NONE
            )))
        );
        assert!(input.pending.is_empty());
        input.parse(b"\xf0\x9f", true);
        input.parse(&[], false);
        input.parse(b"\xa6\x80", false);
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Key(KeyEvent::new(
                KeyCode::Char('🦀'),
                Modifiers::NONE
            )))
        );
    }

    #[tokio::test]
    async fn credential_handoff_quarantines_all_pre_read_input() {
        let (sender, chunks) = mpsc::channel(4);
        let mut input = stream(chunks);
        input.parse(b"/login provider\rDISPOSABLE_KEY\r", true);
        sender.send(Ok(b"MORE_PRE_READ".to_vec())).await.unwrap();
        input.unsent = Some(Ok(b"UNSENT".to_vec()));
        input.discard_for_credentials().unwrap();
        assert!(input.pending.is_empty());
        assert!(input.chunks.try_recv().is_err());
        assert!(input.unsent.is_none());
        input.parse(b"\x1b[200~unfinished", true);
        input.discard_for_credentials().unwrap();
        input.parse(b"DELAYED_SECRET\r", false);
        assert!(input.pending.is_empty());
        input.parse(b"\x1b[201~a", false);
        assert_eq!(
            input.pending.pop_front(),
            Some(InputEvent::Key(KeyEvent::new(
                KeyCode::Char('a'),
                Modifiers::NONE
            )))
        );
        for (prefix, suffix) in [
            (b"\x1b[99;5".as_slice(), b":1uz".as_slice()),
            (b"\x1b[99;5:1", b"uz"),
            (b"\x1b[99;5:2", b"uz"),
        ] {
            input.parse(prefix, true);
            input.discard_for_credentials().unwrap();
            input.parse(suffix, false);
            assert_eq!(
                input.pending,
                VecDeque::from([InputEvent::Key(KeyEvent::new(
                    KeyCode::Char('z'),
                    Modifiers::NONE,
                ))])
            );
            input.pending.clear();
        }
    }

    #[tokio::test]
    async fn suspension_returns_the_already_read_backpressured_chunk() {
        let (sender, mut chunks) = mpsc::channel(1);
        sender.try_send(Ok(b"queued".to_vec())).unwrap();
        let unsent = send_chunk(&sender, Ok(b"retained".to_vec()), &AtomicBool::new(true))
            .unwrap_err()
            .unwrap();
        assert_eq!(chunks.try_recv().unwrap().unwrap(), b"queued");
        assert_eq!(unsent, b"retained");
    }

    #[tokio::test]
    async fn escape_grace_survives_cancelled_reads_without_breaking_split_keys() {
        let (sender, chunks) = mpsc::channel(4);
        let mut stream = stream(chunks);
        sender.send(Ok(b"\x1b".to_vec())).await.unwrap();
        let mut refresh = tokio::time::interval(Duration::from_millis(30));
        let event = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                tokio::select! {
                    event = stream.next() => break event.unwrap().unwrap(),
                    _ = refresh.tick() => {}
                }
            }
        })
        .await
        .expect("redraw cancellation must not renew Escape grace");
        assert_eq!(
            event,
            InputEvent::Key(KeyEvent::new(KeyCode::Esc, Modifiers::NONE))
        );

        sender.send(Ok(b"\x1b".to_vec())).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), stream.next())
                .await
                .is_err()
        );
        sender.send(Ok(b"[13;3u".to_vec())).await.unwrap();
        let event = stream.next().await.unwrap().unwrap();
        assert_eq!(
            event,
            InputEvent::Key(KeyEvent::new(KeyCode::Enter, Modifiers::ALT))
        );
    }

    #[test]
    fn application_key_event_has_no_crossterm_state() {
        let key = KeyEvent::new(KeyCode::Char('a'), Modifiers::CONTROL | Modifiers::SHIFT);
        assert_eq!(key.code, KeyCode::Char('a'));
        assert!(!key.modifiers.is_empty());
    }

    #[test]
    fn decoding_preserves_shift_enter_as_a_typed_event() {
        let decoded = InputStream::decode(term_input::InputEvent::Key(term_input::KeyEvent {
            key: term_input::KeyCode::Enter,
            modifiers: term_input::Modifiers::SHIFT,
        }));
        assert_eq!(
            decoded,
            Some(InputEvent::Key(KeyEvent::new(
                KeyCode::Enter,
                Modifiers::SHIFT
            )))
        );
    }

    #[test]
    fn split_kitty_alt_enter_is_one_key() {
        let mut parser = InputParser::new();
        let first = parser.parse_as_vec(b"\x1b", true);
        assert!(first.is_empty());
        let rest = parser.parse_as_vec(b"[13;3u", true);
        assert_eq!(rest.len(), 1);
        assert_eq!(
            InputStream::decode(rest[0].clone()),
            Some(InputEvent::Key(KeyEvent::new(
                KeyCode::Enter,
                Modifiers::ALT
            )))
        );
    }

    #[tokio::test]
    async fn legacy_controls_and_extended_reports_have_explicit_aliases() {
        let (_sender, receiver) = mpsc::channel(1);
        let mut input = stream(receiver);
        for (bytes, code, modifiers) in [
            (b"\x08".as_slice(), KeyCode::Backspace, Modifiers::NONE),
            (b"\t", KeyCode::Tab, Modifiers::NONE),
            (b"\n", KeyCode::Char('j'), Modifiers::CONTROL),
            (
                b"\x1b\n",
                KeyCode::Char('j'),
                Modifiers::CONTROL | Modifiers::ALT,
            ),
            (b"\x1b[13u", KeyCode::Enter, Modifiers::NONE),
            (b"\r", KeyCode::Enter, Modifiers::NONE),
            (b"\x1d", KeyCode::Char('\x1d'), Modifiers::NONE),
            (b"\x1b[93;5u", KeyCode::Char(']'), Modifiers::CONTROL),
            (b"\x1b[104;5u", KeyCode::Char('h'), Modifiers::CONTROL),
            (b"\x1b[105;5u", KeyCode::Char('i'), Modifiers::CONTROL),
            (b"\x1b[106;5u", KeyCode::Char('j'), Modifiers::CONTROL),
            (b"\x1b[109;5u", KeyCode::Char('m'), Modifiers::CONTROL),
        ] {
            input.parse(bytes, false);
            assert_eq!(input.pending.len(), 1, "{bytes:?}: {:?}", input.pending);
            assert_eq!(
                input.pending.pop_front(),
                Some(InputEvent::Key(KeyEvent::new(code, modifiers))),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn composer_undo_redo_encodings_decode_as_keys() {
        use Modifiers as M;
        for (bytes, code, modifiers) in [
            // Legacy terminals send Ctrl-minus and Ctrl-underscore as one
            // control byte; ESC prefixes the Alt form.
            (b"\x1f".as_slice(), KeyCode::Char('\x1f'), M::NONE),
            (b"\x1b\x1f", KeyCode::Char('\x1f'), M::ALT),
            // Kitty CSI-u preserves the layout key and its modifiers.
            (b"\x1b[45;5u", KeyCode::Char('-'), M::CONTROL),
            (b"\x1b[45;7u", KeyCode::Char('-'), M::CONTROL | M::ALT),
            (b"\x1b[45;6u", KeyCode::Char('-'), M::CONTROL | M::SHIFT),
            (b"\x1b[95;5u", KeyCode::Char('_'), M::CONTROL),
            (b"\x1b[95;7u", KeyCode::Char('_'), M::CONTROL | M::ALT),
            (
                b"\x1b[95;8u",
                KeyCode::Char('_'),
                M::CONTROL | M::ALT | M::SHIFT,
            ),
        ] {
            let events = InputParser::new().parse_as_vec(bytes, false);
            assert_eq!(events.len(), 1, "{bytes:?}");
            assert_eq!(
                InputStream::decode(events[0].clone()),
                Some(InputEvent::Key(KeyEvent::new(code, modifiers))),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn yank_encodings_decode_as_ctrl_and_alt_y() {
        for (bytes, modifiers) in [
            (b"\x19".as_slice(), Modifiers::CONTROL),
            (b"\x1by", Modifiers::ALT),
            (b"\x1b[121;3u", Modifiers::ALT),
        ] {
            let events = InputParser::new().parse_as_vec(bytes, false);
            assert_eq!(events.len(), 1, "{bytes:?}");
            assert_eq!(
                InputStream::decode(events[0].clone()),
                Some(InputEvent::Key(KeyEvent::new(
                    KeyCode::Char('y'),
                    modifiers
                ))),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn csi_u_controls_are_named_keys_with_original_modifiers() {
        for (bytes, code, modifiers) in [
            (b"\x1b[27u".as_slice(), KeyCode::Esc, Modifiers::NONE),
            (b"\x1b[27;2u", KeyCode::Esc, Modifiers::SHIFT),
            (b"\x1b[127u", KeyCode::Backspace, Modifiers::NONE),
            (b"\x1b[8u", KeyCode::Backspace, Modifiers::NONE),
            (b"\x1b[127;3u", KeyCode::Backspace, Modifiers::ALT),
        ] {
            let events = InputParser::new().parse_as_vec(bytes, false);
            assert_eq!(events.len(), 1);
            assert_eq!(
                InputStream::decode(events[0].clone()),
                Some(InputEvent::Key(KeyEvent::new(code, modifiers)))
            );
        }
    }

    #[test]
    fn enabled_mouse_and_private_replies_do_not_become_draft_text() {
        let mut parser = InputParser::new();
        let mut replies = TerminalReplyFilter::default();
        for sequence in [b"\x1b[<64;3;4M".as_slice(), b"\x1b[?1u"] {
            let mut events = Vec::new();
            for frame in replies.feed(sequence, true, false) {
                match frame {
                    query::KeyFrame::Bytes(bytes) => {
                        events.extend(parser.parse_as_vec(&bytes, false))
                    }
                    query::KeyFrame::Boundary => events.extend(parser.parse_as_vec(&[], false)),
                    query::KeyFrame::Key { .. } => {
                        panic!("no enhanced key in a reply/mouse fixture")
                    }
                    query::KeyFrame::ColorsChanged | query::KeyFrame::Rejected(_) => {}
                }
            }
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    term_input::InputEvent::Key(term_input::KeyEvent {
                        key: term_input::KeyCode::Char(_),
                        ..
                    })
                )),
                "sequence {sequence:?} leaked as text: {events:?}"
            );
        }
    }

    #[test]
    fn split_private_reply_is_consumed_without_losing_following_key() {
        let mut replies = TerminalReplyFilter::default();
        assert!(replies.feed(b"\x1b[?1;", false, false).is_empty());
        assert!(
            matches!(replies.feed(b"2cA", false, false).as_slice(), [query::KeyFrame::Boundary, query::KeyFrame::Bytes(bytes)] if bytes == b"A")
        );
        replies.feed(b"\x1b[?1;2c\x1b[?1u\x1b[?1;2c", true, false);
        assert_eq!(replies.keyboard, Some(true));
    }
}
