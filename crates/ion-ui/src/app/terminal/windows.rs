use std::{
    collections::VecDeque,
    io::{self, Write},
    time::{Duration, Instant},
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    terminal,
};

use crossterm_winapi::ConsoleMode;

use crate::{
    FrameScheduler, Key, TermEvent,
    screen::{Modes, terminal_size},
};
use ion_tui::input::PASTE_LIMIT;

pub(super) struct Terminal {
    modes: Modes,
    size: (u16, u16),
    initial_cursor: Option<(u16, u16)>,
    _output_mode: ConsoleOutput,
}

impl Terminal {
    pub fn open() -> io::Result<Self> {
        let (w, h) = terminal::size()?;
        let size = terminal_size(w, h);
        let output_mode = ConsoleOutput::enable()?;
        terminal::enable_raw_mode()?;
        let tty = Self {
            size,
            initial_cursor: crossterm::cursor::position().ok(),
            modes: Modes::default(),
            _output_mode: output_mode,
        };
        tty.enable_input()?;
        Ok(tty)
    }

    fn enable_input(&self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?2004h")?;
        self.modes.set(Modes::PASTE);
        out.write_all(b"\x1b[>7u")?;
        self.modes.set(Modes::PASTE | Modes::INLINE_KITTY);
        out.flush()
    }

    pub fn suspend(&self) -> io::Result<()> {
        let mut out = io::stdout().lock();
        let reset = out
            .write_all(&self.modes.reset(false))
            .and_then(|()| out.flush());
        terminal::disable_raw_mode()?;
        self.modes.set(0);
        reset
    }

    pub fn resume(&mut self) -> io::Result<Option<(u16, u16)>> {
        terminal::enable_raw_mode()?;
        self.enable_input()?;
        let (w, h) = terminal::size()?;
        self.size = terminal_size(w, h);
        Ok(self.recover_cursor())
    }

    pub fn editor_stdio(&self, cmd: &mut tokio::process::Command) -> io::Result<()> {
        use std::fs::OpenOptions;
        cmd.stdin(OpenOptions::new().read(true).open("CONIN$")?)
            .stdout(OpenOptions::new().write(true).open("CONOUT$")?)
            .stderr(OpenOptions::new().write(true).open("CONOUT$")?);
        Ok(())
    }

    pub fn output(&self) -> io::Result<io::Stdout> {
        Ok(io::stdout())
    }

    pub fn initial_cursor(&self) -> Option<(u16, u16)> {
        self.initial_cursor
    }

    pub fn recover_cursor(&mut self) -> Option<(u16, u16)> {
        self.initial_cursor?;
        crossterm::cursor::position().ok()
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn probe(_: &io::Stdout) -> Option<(u16, u16)> {
        terminal::size().ok().map(|(w, h)| terminal_size(w, h))
    }

    pub fn modes(&self) -> Modes {
        self.modes.clone()
    }

    pub fn has_typeahead(&self) -> io::Result<bool> {
        event::poll(Duration::ZERO)
    }

    pub fn read(&mut self, _: Instant, events: &mut VecDeque<TermEvent>) -> io::Result<bool> {
        for _ in events.len()..FrameScheduler::INPUT_BATCH {
            if !event::poll(Duration::ZERO)? {
                break;
            }
            events.extend(translate(event::read()?));
        }
        Ok(true)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.modes.get() != 0 {
            let _ = self.suspend();
        } else {
            let _ = terminal::disable_raw_mode();
        }
    }
}

pub struct ConsoleInput(());

impl ConsoleInput {
    pub fn open() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self(()))
    }

    pub async fn key(&self) -> io::Result<Key> {
        loop {
            if event::poll(Duration::ZERO)? {
                if let Some(TermEvent::Key(key)) = translate(event::read()?) {
                    return Ok(key);
                }
            } else {
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
        }
    }
}

impl Drop for ConsoleInput {
    fn drop(&mut self) {
        const CONSOLE_DRAIN_LIMIT: usize = 65_536;
        // A cooked prompt or resumed TUI must not receive typeahead from the hidden input.
        for _ in 0..CONSOLE_DRAIN_LIMIT {
            if !event::poll(Duration::ZERO).unwrap_or(false) || event::read().is_err() {
                break;
            }
        }
        let _ = terminal::disable_raw_mode();
    }
}

pub struct ConsoleOutput {
    console: ConsoleMode,
    saved: u32,
}

impl ConsoleOutput {
    pub fn enable() -> io::Result<Self> {
        let console = ConsoleMode::new()?;
        let saved = console.mode()?;
        console.set_mode(vt_mode(saved))?;
        Ok(Self { console, saved })
    }
}

impl Drop for ConsoleOutput {
    fn drop(&mut self) {
        // Terminal::drop emits the ANSI resets before the saved console mode is restored.
        let _ = self.console.set_mode(self.saved);
    }
}

const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

fn vt_mode(saved: u32) -> u32 {
    saved | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
}

#[cfg(test)]
#[test]
fn vt_mode_preserves_existing_output_flags() {
    const ENABLE_WRAP_AT_EOL_OUTPUT: u32 = 0x0002;

    let saved = ENABLE_WRAP_AT_EOL_OUTPUT;
    assert_eq!(vt_mode(saved), 0x0007);
    assert_eq!(vt_mode(vt_mode(saved)), vt_mode(saved));
}

pub(super) struct Shutdown(tokio::signal::windows::CtrlC);

impl Shutdown {
    pub fn new() -> io::Result<Self> {
        Ok(Self(tokio::signal::windows::ctrl_c()?))
    }

    pub async fn recv(&mut self, editor: bool) -> io::Result<u8> {
        loop {
            self.0.recv().await.ok_or(io::ErrorKind::BrokenPipe)?;
            if !editor {
                return Ok(130);
            }
        }
    }

    pub fn editor_done(&mut self) -> io::Result<()> {
        *self = Self::new()?;
        Ok(())
    }
}

fn translate(ev: Event) -> Option<TermEvent> {
    let key = match ev {
        Event::Resize(w, h) => return Some(TermEvent::Resize(w, h)),
        Event::Paste(s) if s.contains('\x03') => return Some(TermEvent::PasteAborted),
        Event::Paste(s) if s.len() > PASTE_LIMIT => return Some(TermEvent::PasteTooLarge),
        Event::Mouse(mouse) => {
            use crate::Pointer;
            let kind = match mouse.kind {
                MouseEventKind::ScrollUp => return Some(TermEvent::MouseWheel(-1)),
                MouseEventKind::ScrollDown => return Some(TermEvent::MouseWheel(1)),
                MouseEventKind::Down(MouseButton::Left) => Pointer::Down,
                MouseEventKind::Drag(MouseButton::Left) => Pointer::Drag,
                MouseEventKind::Up(MouseButton::Left) => Pointer::Up,
                _ => return None,
            };
            return Some(TermEvent::Pointer {
                kind,
                x: mouse.column,
                y: mouse.row,
            });
        }
        Event::Paste(s) => return Some(TermEvent::Paste(s)),
        Event::Key(key)
            if key.kind == KeyEventKind::Repeat
                && key.code == KeyCode::Enter
                && !key.modifiers.contains(KeyModifiers::SHIFT) =>
        {
            return None;
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => key,
        _ => return None,
    };
    let mods = key.modifiers;
    let word = mods.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
    let key = match key.code {
        KeyCode::Char(']') if mods == KeyModifiers::CONTROL | KeyModifiers::ALT => Key::JumpBack,
        KeyCode::Char(c) if mods.contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT) => {
            Key::CtrlShift(c.to_ascii_lowercase())
        }
        KeyCode::Char(c) if mods.contains(KeyModifiers::CONTROL) => {
            Key::Ctrl(c.to_ascii_lowercase())
        }
        KeyCode::Char(c) if mods.contains(KeyModifiers::ALT) => Key::AltChar(c),
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter if mods == KeyModifiers::ALT => Key::AltEnter,
        KeyCode::Enter if mods == KeyModifiers::SHIFT => Key::ShiftEnter,
        KeyCode::Enter if mods.is_empty() => Key::Enter,
        KeyCode::Esc => Key::Escape,
        KeyCode::BackTab => Key::ShiftTab,
        KeyCode::Tab if mods.contains(KeyModifiers::SHIFT) => Key::ShiftTab,
        KeyCode::Tab if mods.is_empty() => Key::Tab,
        KeyCode::Backspace if word => Key::DeleteWordBack,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete if word => Key::DeleteWordForward,
        KeyCode::Delete => Key::Delete,
        KeyCode::Left if word => Key::WordLeft,
        KeyCode::Left => Key::Left,
        KeyCode::Right if word => Key::WordRight,
        KeyCode::Right => Key::Right,
        KeyCode::Up if mods.contains(KeyModifiers::ALT) => Key::AltUp,
        KeyCode::Up if mods.contains(KeyModifiers::CONTROL) => Key::CtrlUp,
        KeyCode::Up => Key::Up,
        KeyCode::Down if mods.contains(KeyModifiers::ALT) => Key::AltDown,
        KeyCode::Down if mods.contains(KeyModifiers::CONTROL) => Key::CtrlDown,
        KeyCode::Down => Key::Down,
        KeyCode::Home if mods.contains(KeyModifiers::CONTROL) => Key::CtrlHome,
        KeyCode::Home => Key::Home,
        KeyCode::End if mods.contains(KeyModifiers::CONTROL) => Key::CtrlEnd,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::F(10) => Key::ToggleFullscreen,
        _ => return None,
    };
    Some(TermEvent::Key(key))
}

pub(super) fn disconnected(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::BrokenPipe
}
