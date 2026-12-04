use rustix::termios::{self, OptionalActions, Termios};
use std::fs::File;
use std::io::{self, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::style::{Attribute, SetAttribute};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};

use crate::capabilities::{CapabilitySupport, TerminalCapabilities};
use crate::requirements::TerminalRequirements;
use crate::session::TerminalOutput;

#[derive(Clone, Copy)]
pub(crate) enum PrivateMode {
    Graphemes,
    AppearanceNotifications,
}

impl PrivateMode {
    const ALL: [Self; 2] = [Self::Graphemes, Self::AppearanceNotifications];

    fn set_sequence(self) -> &'static [u8] {
        match self {
            Self::Graphemes => b"\x1b[?2027h",
            Self::AppearanceNotifications => b"\x1b[?2031h",
        }
    }

    fn reset_sequence(self) -> &'static [u8] {
        match self {
            Self::Graphemes => b"\x1b[?2027l",
            Self::AppearanceNotifications => b"\x1b[?2031l",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Surface {
    Primary,
    Alternate,
    Indeterminate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Keyboard {
    Unowned,
    Owned,
    Indeterminate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Active,
    Suspended,
    Failed { restored: bool },
}

pub(super) struct RawMode {
    terminal: File,
    original: Termios,
}

impl RawMode {
    fn capture() -> io::Result<Self> {
        // Match InputStream's controlling terminal, not a possibly redirected
        // stdin TTY. Restore through this same descriptor even after redirection.
        let terminal = File::open("/dev/tty")?;
        let original = rustix::io::retry_on_intr(|| termios::tcgetattr(&terminal))?;
        Ok(Self { terminal, original })
    }

    fn enable(&self) -> io::Result<()> {
        let mut raw = self.original.clone();
        raw.make_raw();
        // Background job-control can interrupt this ioctl before `fg`. Setting
        // absolute attributes is idempotent, unlike keyboard-stack push/pop.
        rustix::io::retry_on_intr(|| {
            termios::tcsetattr(&self.terminal, OptionalActions::Now, &raw)
        })?;
        Ok(())
    }

    fn restore(&self) -> io::Result<()> {
        rustix::io::retry_on_intr(|| {
            termios::tcsetattr(&self.terminal, OptionalActions::Now, &self.original)
        })?;
        Ok(())
    }
}

/// All physical output and mode custody share one lock, including the panic
/// hook. An ambiguous write consumes destructive authority: retrying a pop
/// could remove the caller's keyboard stack rather than ours.
pub(crate) struct TerminalState<W> {
    pub(crate) output: TerminalOutput<W>,
    pub(crate) requirements: TerminalRequirements,
    capabilities: TerminalCapabilities,
    lifecycle: Lifecycle,
    panic_generation: Arc<AtomicU64>,
    acquired_generation: u64,
    raw: Option<RawMode>,
    paste: bool,
    mouse: bool,
    // True only after DECRQM captured a supported, reset bit. Unlike a
    // keyboard pop, restoring a captured absolute bit is safe to retry even
    // when enable/reset writes have an ambiguous physical outcome.
    modified_modes: [bool; 2],
    surface: Surface,
    primary_keyboard: Keyboard,
    alternate_keyboard: Keyboard,
}

// Cancellation revokes admission but cannot synchronously take the TTY back
// from a possibly still-running external program. Only completed recovery
// disarms this guard; all physical restoration remains with TerminalState.
pub(super) struct ExternalCustody<W: Write> {
    pub(super) owner: Arc<Mutex<TerminalState<W>>>,
    pub(super) completed: bool,
}

impl<W: Write> Drop for ExternalCustody<W> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = match self.owner.lock() {
                Ok(state) => state,
                Err(error) => error.into_inner(),
            };
            state.fail();
        }
    }
}

impl<W: Write> TerminalState<W> {
    pub(crate) fn new(
        output: TerminalOutput<W>,
        requirements: TerminalRequirements,
        panic_generation: Arc<AtomicU64>,
    ) -> Self {
        let acquired_generation = panic_generation.load(Ordering::SeqCst);
        Self {
            output,
            requirements,
            capabilities: TerminalCapabilities::default(),
            lifecycle: Lifecycle::Suspended,
            panic_generation,
            acquired_generation,
            raw: None,
            paste: false,
            mouse: false,
            modified_modes: [false; 2],
            surface: Surface::Primary,
            primary_keyboard: Keyboard::Unowned,
            alternate_keyboard: Keyboard::Unowned,
        }
    }

    pub(crate) fn usable(&self) -> io::Result<()> {
        if self.lifecycle == Lifecycle::Active && !self.panic_invalidated() {
            Ok(())
        } else {
            Err(io::Error::other("terminal is suspended or failed"))
        }
    }

    fn panic_invalidated(&self) -> bool {
        self.acquired_generation == u64::MAX
            || self.panic_generation.load(Ordering::SeqCst) != self.acquired_generation
    }

    pub(crate) fn fail(&mut self) {
        self.lifecycle = Lifecycle::Failed {
            restored: self.lifecycle == Lifecycle::Suspended
                || self.lifecycle == Lifecycle::Failed { restored: true },
        };
    }

    pub(crate) fn is_alt_screen(&self) -> io::Result<bool> {
        self.usable()?;
        Ok(self.surface == Surface::Alternate)
    }

    fn push_keyboard(&mut self, alternate: bool) -> io::Result<()> {
        let custody = if alternate {
            &mut self.alternate_keyboard
        } else {
            &mut self.primary_keyboard
        };
        if *custody != Keyboard::Unowned {
            return Err(io::Error::other("keyboard stack custody is not available"));
        }
        *custody = Keyboard::Indeterminate;
        execute!(
            self.output,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        )?;
        *custody = Keyboard::Owned;
        Ok(())
    }

    fn pop_keyboard(&mut self, alternate: bool) -> io::Result<()> {
        let custody = if alternate {
            &mut self.alternate_keyboard
        } else {
            &mut self.primary_keyboard
        };
        match *custody {
            Keyboard::Unowned => return Ok(()),
            Keyboard::Indeterminate => {
                return Err(io::Error::other("keyboard stack outcome is indeterminate"));
            }
            Keyboard::Owned => {}
        }
        *custody = Keyboard::Indeterminate;
        execute!(self.output, PopKeyboardEnhancementFlags)?;
        *custody = Keyboard::Unowned;
        Ok(())
    }

    pub(crate) fn enter_alt_screen(&mut self) -> io::Result<()> {
        self.usable()?;
        if self.surface == Surface::Alternate {
            return Ok(());
        }
        let result = (|| {
            self.surface = Surface::Indeterminate;
            execute!(self.output, EnterAlternateScreen)?;
            self.surface = Surface::Alternate;
            if self.capabilities.kitty_keyboard == CapabilitySupport::Supported {
                self.push_keyboard(true)?;
            }
            self.mouse = true;
            execute!(self.output, EnableMouseCapture)
        })();
        if result.is_err() {
            self.fail();
        }
        result
    }

    fn leave_surface(&mut self) -> io::Result<()> {
        self.surface = Surface::Indeterminate;
        execute!(self.output, LeaveAlternateScreen)?;
        self.surface = Surface::Primary;
        Ok(())
    }

    pub(super) fn reconcile_external_surface(&mut self, report: Option<u8>) -> io::Result<()> {
        self.usable()?;
        let result = (|| {
            if self.surface != Surface::Primary
                || self.primary_keyboard != Keyboard::Unowned
                || self.alternate_keyboard != Keyboard::Unowned
            {
                return Err(io::Error::other(
                    "external surface recovery requires unowned keyboard stacks",
                ));
            }
            match report {
                // Leave the positively observed foreign surface, not its
                // unknown keyboard stack or our newly configured mouse modes.
                Some(1) => self.leave_surface(),
                Some(3) => Err(io::Error::other(
                    "terminal alternate screen is permanently set",
                )),
                // Unreporting terminals retain the cooperative-editor contract:
                // no observation authorizes a blind reset of their saved cursor.
                None | Some(0 | 2 | 4) => Ok(()),
                Some(_) => Err(io::Error::other("invalid terminal surface report")),
            }
        })();
        if result.is_err() {
            self.fail();
        }
        result
    }

    pub(super) fn caller_baseline(&self) -> io::Result<RawMode> {
        self.usable()?;
        let raw = self
            .raw
            .as_ref()
            .ok_or_else(|| io::Error::other("terminal has no caller termios baseline"))?;
        // Suspension releases its raw lease. Retain the original attributes and
        // the same controlling TTY independently across the external operation.
        Ok(RawMode {
            terminal: raw.terminal.try_clone()?,
            original: raw.original.clone(),
        })
    }

    pub(super) fn restore_external_baseline(&mut self, baseline: RawMode) -> io::Result<()> {
        let result = baseline.restore();
        if result.is_err() {
            // The external operation is complete. Keep retry authority for
            // final cleanup if restoring the known absolute attributes failed.
            self.raw = Some(baseline);
            self.lifecycle = Lifecycle::Failed { restored: false };
        }
        result
    }

    pub(crate) fn leave_alt_screen(&mut self) -> io::Result<()> {
        self.usable()?;
        if self.surface == Surface::Primary {
            return Ok(());
        }
        let result = (|| {
            self.pop_keyboard(true)?;
            execute!(self.output, DisableMouseCapture)?;
            self.mouse = false;
            self.leave_surface()
        })();
        if result.is_err() {
            self.fail();
        }
        result
    }

    pub(crate) fn activate(&mut self) -> io::Result<()> {
        if self.panic_invalidated() {
            self.fail();
        }
        match self.lifecycle {
            Lifecycle::Active => return Ok(()),
            Lifecycle::Failed { .. } => return Err(io::Error::other("terminal lifecycle failed")),
            Lifecycle::Suspended => {}
        }
        let result = (|| {
            self.raw.insert(RawMode::capture()?).enable()?;
            self.lifecycle = Lifecycle::Active;
            if self.requirements.bracketed_paste {
                self.paste = true;
                execute!(self.output, EnableBracketedPaste)?;
                self.capabilities.bracketed_paste = CapabilitySupport::Supported;
            } else {
                self.capabilities.bracketed_paste = CapabilitySupport::Unsupported;
            }
            if self.requirements.mouse {
                self.mouse = true;
                execute!(self.output, EnableMouseCapture)?;
                self.capabilities.mouse = CapabilitySupport::Supported;
            } else {
                self.capabilities.mouse = CapabilitySupport::Unsupported;
            }
            self.capabilities.kitty_keyboard = if self.requirements.keyboard_enhancement {
                CapabilitySupport::Unknown
            } else {
                CapabilitySupport::Unsupported
            };
            Ok(())
        })();
        if result.is_err() {
            self.fail();
            let _ = self.restore();
        }
        result
    }

    pub(crate) fn set_keyboard_support(&mut self, observed: Option<bool>) -> io::Result<()> {
        self.usable()?;
        self.capabilities.kitty_keyboard = match observed {
            Some(true) => CapabilitySupport::Supported,
            Some(false) => CapabilitySupport::Unsupported,
            None => CapabilitySupport::Unknown,
        };
        if observed == Some(true)
            && let Err(error) = self.push_keyboard(false)
        {
            self.fail();
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn set_mode(&mut self, mode: PrivateMode, prior: Option<u8>) -> io::Result<()> {
        self.usable()?;
        // 0 = unknown, 1 = set, 2 = reset, 3/4 = permanently set/reset.
        // Never change a bit whose prior reset state was not captured.
        let modified = &mut self.modified_modes[mode as usize];
        if prior != Some(2) || *modified {
            return Ok(());
        }
        *modified = true;
        let result = self
            .output
            .write_all(mode.set_sequence())
            .and_then(|()| self.output.flush());
        if result.is_err() {
            self.fail();
        }
        result
    }

    pub(crate) fn restore(&mut self) -> io::Result<()> {
        if self.panic_invalidated() {
            self.fail();
        }
        if matches!(
            self.lifecycle,
            Lifecycle::Suspended | Lifecycle::Failed { restored: true }
        ) {
            return Ok(());
        }
        let mut first_error = None;
        let mut record = |result: io::Result<()>| {
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        };
        for mode in PrivateMode::ALL {
            let modified = &mut self.modified_modes[mode as usize];
            if *modified {
                let result = self
                    .output
                    .write_all(mode.reset_sequence())
                    .and_then(|()| self.output.flush());
                if result.is_ok() {
                    *modified = false;
                }
                record(result);
            }
        }
        if self.mouse {
            let result = execute!(self.output, DisableMouseCapture);
            if result.is_ok() {
                self.mouse = false;
            }
            record(result);
        }
        if self.surface == Surface::Alternate {
            record(self.pop_keyboard(true));
        }
        if self.surface != Surface::Primary {
            // Leaving is idempotent; popping on an unknown surface is not.
            record(self.leave_surface());
        }
        if self.surface == Surface::Primary {
            record(self.pop_keyboard(false));
        }
        if self.paste {
            let result = execute!(self.output, DisableBracketedPaste);
            if result.is_ok() {
                self.paste = false;
            }
            record(result);
        }
        record(execute!(self.output, Show));
        record(execute!(self.output, SetAttribute(Attribute::Reset)));
        if let Some(raw) = &self.raw {
            let result = raw.restore();
            if result.is_ok() {
                self.raw = None;
            }
            record(result);
        }
        record(self.output.flush());
        if self.primary_keyboard == Keyboard::Indeterminate
            || self.alternate_keyboard == Keyboard::Indeterminate
            || self.surface == Surface::Indeterminate
        {
            record(Err(io::Error::other(
                "terminal mode outcome is indeterminate",
            )));
        }
        if first_error.is_some() {
            self.fail();
        } else {
            self.lifecycle = match self.lifecycle {
                Lifecycle::Failed { .. } => Lifecycle::Failed { restored: true },
                _ => Lifecycle::Suspended,
            };
        }
        first_error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPTURED_MODES: [(PrivateMode, &str, &str); 2] = [
        (PrivateMode::Graphemes, "\x1b[?2027h", "\x1b[?2027l"),
        (
            PrivateMode::AppearanceNotifications,
            "\x1b[?2031h",
            "\x1b[?2031l",
        ),
    ];

    fn active() -> TerminalState<Vec<u8>> {
        let mut state = TerminalState::new(
            TerminalOutput::new(Vec::new(), None).unwrap(),
            TerminalRequirements::default(),
            Default::default(),
        );
        state.lifecycle = Lifecycle::Active;
        state.capabilities.kitty_keyboard = CapabilitySupport::Supported;
        state.push_keyboard(false).unwrap();
        state
    }

    #[test]
    fn external_surface_recovery_leaves_only_a_reported_foreign_alternate() {
        for report in [None, Some(0), Some(1), Some(2), Some(4)] {
            let mut state = active();
            state.pop_keyboard(false).unwrap();
            state.output.output.clear();
            state.mouse = true;
            state.reconcile_external_surface(report).unwrap();
            assert_eq!(
                state.output.output,
                if report == Some(1) {
                    b"\x1b[?1049l".as_slice()
                } else {
                    b""
                },
                "{report:?}"
            );
            assert!(
                state.mouse,
                "foreign recovery must retain configured root mouse input"
            );
            state.set_keyboard_support(Some(true)).unwrap();
            state.restore().unwrap();
            let text = String::from_utf8_lossy(&state.output.output);
            assert_eq!(
                text.matches("\x1b[<1u").count(),
                1,
                "only our later primary push may be popped"
            );
            assert_eq!(
                text.matches("\x1b[?1049l").count(),
                usize::from(report == Some(1))
            );
        }
        for owned_keyboard in [false, true] {
            let mut state = active();
            if !owned_keyboard {
                state.pop_keyboard(false).unwrap();
            }
            state.output.output.clear();
            assert!(
                state
                    .reconcile_external_surface(if owned_keyboard { Some(1) } else { Some(3) })
                    .is_err()
            );
            assert!(state.output.output.is_empty());
            assert!(state.usable().is_err());
        }
    }

    #[test]
    fn abandoned_external_custody_revokes_admission_without_reclaiming_a_live_program() {
        for reacquiring in [false, true] {
            let mut state = active();
            if !reacquiring {
                state.restore().unwrap();
            }
            state.output.output.clear();
            let owner = Arc::new(Mutex::new(state));
            drop(ExternalCustody {
                owner: Arc::clone(&owner),
                completed: false,
            });
            let mut state = owner.lock().unwrap();
            assert!(state.usable().is_err());
            assert!(state.activate().is_err());
            assert!(
                state.output.output.is_empty(),
                "dropping custody is not permission to write to the external terminal"
            );
            state.restore().unwrap();
            let text = String::from_utf8_lossy(&state.output.output);
            assert_eq!(text.matches("\x1b[<1u").count(), usize::from(reacquiring));
            if !reacquiring {
                assert!(
                    text.is_empty(),
                    "the external operation may still be running"
                );
            }
        }
    }

    #[test]
    fn captured_modes_change_only_a_captured_reset_bit_and_restores_once() {
        for (mode, set, reset) in CAPTURED_MODES {
            for prior in [None, Some(0), Some(1), Some(3), Some(4)] {
                let mut state = active();
                state.set_mode(mode, prior).unwrap();
                state.restore().unwrap();
                assert!(
                    !String::from_utf8_lossy(&state.output.output).contains(set)
                        && !String::from_utf8_lossy(&state.output.output).contains(reset),
                    "{prior:?}"
                );
            }
            let mut state = active();
            state.set_mode(mode, Some(2)).unwrap();
            state.set_mode(mode, Some(2)).unwrap();
            state.enter_alt_screen().unwrap();
            state.leave_alt_screen().unwrap();
            state.restore().unwrap();
            state.restore().unwrap();
            let text = String::from_utf8_lossy(&state.output.output);
            assert_eq!(text.matches(set).count(), 1);
            assert_eq!(text.matches(reset).count(), 1);
            assert!(!state.modified_modes[mode as usize]);
            // A new acquisition must capture again, not reuse the previous bit.
            state.lifecycle = Lifecycle::Active;
            state.set_mode(mode, Some(1)).unwrap();
            state.restore().unwrap();
            let text = String::from_utf8_lossy(&state.output.output);
            assert_eq!(text.matches(set).count(), 1);
            assert_eq!(text.matches(reset).count(), 1);
        }
    }

    #[test]
    fn captured_modes_panic_restoration_uses_the_same_custody() {
        for (mode, _, reset) in CAPTURED_MODES {
            let mut state = active();
            state.set_mode(mode, Some(2)).unwrap();
            let owner = std::sync::Mutex::new(state);
            super::super::record_panic(&owner.lock().unwrap().panic_generation);
            super::super::restore_on_panic(&owner);
            super::super::restore_on_panic(&owner);
            let state = owner.lock().unwrap();
            assert!(state.usable().is_err());
            assert_eq!(
                String::from_utf8_lossy(&state.output.output)
                    .matches(reset)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn captured_modes_capture_failure_keeps_restoration_authority() {
        for (mode, _, reset) in CAPTURED_MODES {
            let mut state = active();
            state.output.capture = Some(
                std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap(),
            );
            assert!(state.set_mode(mode, Some(2)).is_err());
            assert!(state.modified_modes[mode as usize]);
            assert!(state.usable().is_err());
            state.output.capture = None;
            state.restore().unwrap();
            assert!(!state.modified_modes[mode as usize]);
            assert_eq!(
                String::from_utf8_lossy(&state.output.output)
                    .matches(reset)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn captured_modes_partial_writes_and_flush_faults_fail_closed_and_restore() {
        for (mode, set, reset) in CAPTURED_MODES {
            struct Fault {
                bytes: Vec<u8>,
                remaining: usize,
                flush_fault: bool,
            }
            impl Write for Fault {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    let count = bytes.len().min(self.remaining);
                    if count == 0 {
                        return Err(io::Error::other("write fault"));
                    }
                    self.bytes.extend_from_slice(&bytes[..count]);
                    self.remaining -= count;
                    Ok(count)
                }
                fn flush(&mut self) -> io::Result<()> {
                    if self.flush_fault {
                        Err(io::Error::other("flush fault"))
                    } else {
                        Ok(())
                    }
                }
            }
            // Exercise every short-write boundary, plus physically complete writes
            // followed by failed flush, for both enable and restoration.
            for restoring in [false, true] {
                for budget in 0..=set.len() {
                    let mut state = TerminalState::new(
                        TerminalOutput::new(
                            Fault {
                                bytes: Vec::new(),
                                remaining: usize::MAX,
                                flush_fault: false,
                            },
                            None,
                        )
                        .unwrap(),
                        TerminalRequirements::default(),
                        Default::default(),
                    );
                    state.lifecycle = Lifecycle::Active;
                    if restoring {
                        state.set_mode(mode, Some(2)).unwrap();
                    }
                    state.output.output.remaining = budget;
                    state.output.output.flush_fault = budget == set.len();
                    let result = if restoring {
                        state.restore()
                    } else {
                        state.set_mode(mode, Some(2))
                    };
                    assert!(result.is_err());
                    assert!(state.modified_modes[mode as usize]);
                    assert!(state.usable().is_err());
                    let after_fault = state.output.output.bytes.len();
                    state.output.output.remaining = usize::MAX;
                    state.output.output.flush_fault = false;
                    state.restore().unwrap();
                    let restored = state.output.output.bytes.clone();
                    state.restore().unwrap();
                    assert_eq!(state.output.output.bytes, restored);
                    assert!(restored[after_fault..].starts_with(reset.as_bytes()));
                    assert!(!state.modified_modes[mode as usize]);
                    assert!(
                        state.usable().is_err(),
                        "restoration cannot revive a failed owner"
                    );
                }
            }
        }
    }
    #[test]
    fn keyboard_custody_follows_surfaces_and_restoration_is_idempotent() {
        let mut state = active();
        state.enter_alt_screen().unwrap();
        state.enter_alt_screen().unwrap();
        state.leave_alt_screen().unwrap();
        state.enter_alt_screen().unwrap();
        state.restore().unwrap();
        state.restore().unwrap();
        let bytes = &state.output.output;
        let text = String::from_utf8_lossy(bytes);
        assert_eq!(text.matches("\x1b[>3u").count(), 3);
        assert_eq!(text.matches("\x1b[<1u").count(), 3);
        assert!(
            text.ends_with("\x1b[<1u\x1b[?1049l\x1b[<1u\x1b[?25h\x1b[0m"),
            "{text:?}"
        );
    }

    #[test]
    fn panic_restoration_does_not_pop_twice_or_touch_a_suspended_owner() {
        use std::sync::Mutex;
        let owner = Mutex::new(active());
        {
            let mut state = owner.lock().unwrap();
            state.enter_alt_screen().unwrap();
            let before_panic = state.output.output.clone();
            super::super::record_panic(&state.panic_generation);
            super::super::restore_on_panic(&owner);
            assert_eq!(state.output.output, before_panic, "busy hook cannot pop");
            assert!(
                state.usable().is_err(),
                "invalidation cannot require the lock"
            );
        }
        super::super::restore_on_panic(&owner);
        let mut state = owner.lock().unwrap();
        let restored = state.output.output.clone();
        state.restore().unwrap();
        assert_eq!(state.output.output, restored);
        assert!(state.usable().is_err());
        assert!(state.activate().is_err());
        assert_eq!(
            String::from_utf8_lossy(&restored)
                .matches("\x1b[<1u")
                .count(),
            2
        );
        drop(state);

        let suspended = Mutex::new(TerminalState::new(
            TerminalOutput::new(Vec::new(), None).unwrap(),
            TerminalRequirements::default(),
            Default::default(),
        ));
        super::super::restore_on_panic(&suspended);
        assert!(suspended.lock().unwrap().output.output.is_empty());
    }

    #[test]
    fn unknown_surface_never_authorizes_an_alternate_or_duplicate_primary_pop() {
        let mut state = TerminalState::new(
            TerminalOutput::new(
                FlushFault {
                    bytes: Vec::new(),
                    fail: false,
                },
                None,
            )
            .unwrap(),
            TerminalRequirements::default(),
            Default::default(),
        );
        state.lifecycle = Lifecycle::Active;
        state.capabilities.kitty_keyboard = CapabilitySupport::Supported;
        state.push_keyboard(false).unwrap();
        state.output.output.fail = true;
        assert!(state.enter_alt_screen().is_err());
        state.output.output.fail = false;
        state.restore().unwrap();
        state.restore().unwrap();
        let text = String::from_utf8_lossy(&state.output.output.bytes);
        assert_eq!(text.matches("\x1b[>3u").count(), 1);
        assert_eq!(text.matches("\x1b[<1u").count(), 1);
        assert!(text.contains("\x1b[?1049l\x1b[<1u"), "{text:?}");
    }

    #[test]
    fn capture_failure_after_physical_output_consumes_pop_authority() {
        let mut state = active();
        state.output.capture =
            Some(std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap());
        assert!(state.restore().is_err());
        let after_fault = state.output.output.len();
        state.output.capture = None;
        assert!(state.restore().is_err());
        assert!(state.restore().is_err());
        let later = String::from_utf8_lossy(&state.output.output[after_fault..]);
        assert!(!later.contains("\x1b[<"), "{later:?}");
        assert!(state.usable().is_err());
    }

    #[test]
    fn poisoned_cleanup_keeps_an_interrupted_pop_indeterminate() {
        use std::sync::Mutex;
        struct PanicFlush {
            bytes: Vec<u8>,
            panic: bool,
        }
        impl Write for PanicFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                assert!(!self.panic, "flush panic");
                Ok(())
            }
        }
        let mut state = TerminalState::new(
            TerminalOutput::new(
                PanicFlush {
                    bytes: Vec::new(),
                    panic: false,
                },
                None,
            )
            .unwrap(),
            TerminalRequirements::default(),
            Default::default(),
        );
        state.lifecycle = Lifecycle::Active;
        state.push_keyboard(false).unwrap();
        let owner = Mutex::new(state);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut state = owner.lock().unwrap();
            state.output.output.panic = true;
            let _ = state.restore();
        }));
        assert!(result.is_err());
        owner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .output
            .output
            .panic = false;
        super::super::restore_on_panic(&owner);
        let mut state = owner.lock().unwrap_or_else(|error| error.into_inner());
        assert!(state.restore().is_err());
        assert!(state.usable().is_err());
        let text = String::from_utf8_lossy(&state.output.output.bytes);
        assert_eq!(text.matches("\x1b[<1u").count(), 1, "{text:?}");
    }

    #[test]
    fn short_write_then_failure_does_not_retry_an_incomplete_pop() {
        struct ShortFault {
            bytes: Vec<u8>,
            remaining: usize,
        }
        impl Write for ShortFault {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = bytes.len().min(self.remaining);
                if count == 0 {
                    return Err(io::Error::other("short write fault"));
                }
                self.bytes.extend_from_slice(&bytes[..count]);
                self.remaining -= count;
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut state = TerminalState::new(
            TerminalOutput::new(
                ShortFault {
                    bytes: Vec::new(),
                    remaining: usize::MAX,
                },
                None,
            )
            .unwrap(),
            TerminalRequirements::default(),
            Default::default(),
        );
        state.lifecycle = Lifecycle::Active;
        state.capabilities.kitty_keyboard = CapabilitySupport::Supported;
        state.push_keyboard(false).unwrap();
        state.enter_alt_screen().unwrap();
        state.output.output.remaining = 2;
        assert!(state.leave_alt_screen().is_err());
        let after_fault = state.output.output.bytes.len();
        state.output.output.remaining = usize::MAX;
        assert!(state.restore().is_err());
        assert!(state.restore().is_err());
        let later = String::from_utf8_lossy(&state.output.output.bytes[after_fault..]);
        assert_eq!(later.matches("\x1b[<1u").count(), 1, "{later:?}");
        assert!(later.contains("\x1b[?1049l\x1b[<1u"), "{later:?}");
    }

    struct FlushFault {
        bytes: Vec<u8>,
        fail: bool,
    }

    impl Write for FlushFault {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail {
                Err(io::Error::other("flush fault"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn ambiguous_pop_flush_never_retries_the_callers_stack() {
        let mut state = TerminalState::new(
            TerminalOutput::new(
                FlushFault {
                    bytes: Vec::new(),
                    fail: false,
                },
                None,
            )
            .unwrap(),
            TerminalRequirements::default(),
            Default::default(),
        );
        state.lifecycle = Lifecycle::Active;
        state.capabilities.kitty_keyboard = CapabilitySupport::Supported;
        state.push_keyboard(false).unwrap();
        state.enter_alt_screen().unwrap();
        state.output.output.fail = true;
        assert!(state.leave_alt_screen().is_err());
        state.output.output.fail = false;
        assert!(state.restore().is_err());
        assert!(state.restore().is_err());
        let text = String::from_utf8_lossy(&state.output.output.bytes);
        assert_eq!(text.matches("\x1b[<1u").count(), 2, "{text:?}");
        assert!(state.activate().is_err());
        assert!(state.usable().is_err());
    }
}
