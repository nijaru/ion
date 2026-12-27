use std::io::{self, Write};

use super::{ShadowDiff, WriteStatus};

/// Root Program Status record (OSC 7501). No free text leaves the terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProgramStatus {
    Idle,
    Working,
    Question,
    Permission,
    Done,
    Error,
    Clear,
}

impl<W: Write> ShadowDiff<W> {
    /// Reports without probing: unknown OSCs are ignored, and unlike a query
    /// a report can't generate a reply in the user's input stream.
    pub fn program_status(&mut self, app: &str, status: ProgramStatus) -> io::Result<WriteStatus> {
        if !(1..=32).contains(&app.len())
            || !app
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let state = match status {
            ProgramStatus::Idle => "idle",
            ProgramStatus::Working => "working",
            ProgramStatus::Question => "blocked:kind=question",
            ProgramStatus::Permission => "blocked:kind=permission",
            ProgramStatus::Done => "done",
            ProgramStatus::Error => "error",
            ProgramStatus::Clear => return self.osc(b"\x1b]7501;state=clear\x1b\\".to_vec()),
        };
        self.osc(format!("\x1b]7501;state={state}:app={app}\x1b\\").into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_status_only_accepts_app_identifiers() {
        let mut out = ShadowDiff::new(Vec::new());
        for app in ["", "bad:msg=secret", "bad\x07", &"a".repeat(33)] {
            assert!(out.program_status(app, ProgramStatus::Working).is_err());
        }
        assert!(out.into_inner().is_empty());
    }
}
