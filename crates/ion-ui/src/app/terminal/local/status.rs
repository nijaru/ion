use std::io::{self, Write};

use ion_agent::{CompactOutcome, RequestKind, RuntimeError};
use ion_session::TurnOutcome;
use ion_tui::screen::ProgramStatus as State;

use crate::ShadowDiff;

pub(super) struct Reporter {
    last: Option<State>,
    resting: State,
}

impl Reporter {
    pub(super) fn new() -> Self {
        Self {
            last: None,
            resting: State::Idle,
        }
    }

    pub(super) fn admission(&mut self, error: Option<&RuntimeError>) {
        self.resting = match error {
            None | Some(RuntimeError::AdmissionCancelled | RuntimeError::RecoveryCancelled) => {
                State::Idle
            }
            Some(_) => State::Error,
        };
    }

    pub(super) fn joined(&mut self, outcome: Result<&TurnOutcome, &RuntimeError>) {
        self.resting = match outcome {
            Ok(TurnOutcome::Completed) => State::Done,
            Ok(TurnOutcome::Stopped) => State::Idle,
            Ok(TurnOutcome::Failed(_) | TurnOutcome::MaxTokens) | Err(_) => State::Error,
        };
    }

    pub(super) fn compacted(&mut self, outcome: &Result<CompactOutcome, RuntimeError>) {
        self.resting = match outcome {
            Ok(CompactOutcome::Cancelled) => State::Idle,
            Ok(_) => State::Done,
            Err(_) => State::Error,
        };
    }

    pub(super) fn sync(
        &mut self,
        out: &mut ShadowDiff<impl Write>,
        working: bool,
        blocked: Option<&RequestKind>,
    ) -> io::Result<()> {
        let state = match blocked {
            Some(RequestKind::Approval { .. }) => State::Permission,
            Some(RequestKind::Question { .. }) => State::Question,
            _ if working => State::Working,
            _ => self.resting,
        };
        self.report(out, state)
    }

    pub(super) fn report(
        &mut self,
        out: &mut ShadowDiff<impl Write>,
        state: State,
    ) -> io::Result<()> {
        // Don't interrupt a partial frame. Retry the latest state on the next tick.
        if self.last != Some(state) && !out.has_pending_output() {
            out.program_status("ion", state)?;
            self.last = Some(state);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_agent::{PreToolCall, ToolOrigin};
    use ion_session::{OccurrenceId, Seq, TurnId};

    #[test]
    fn program_status_reports_only_transitions_without_decision_or_failure_text() {
        let mut reporter = Reporter::new();
        let mut out = ShadowDiff::new(Vec::new());
        let question = RequestKind::Question {
            at: OccurrenceId {
                seq: Seq(1),
                idx: 0,
            },
            text: "private question".into(),
        };
        let approval = RequestKind::Approval {
            call: PreToolCall {
                origin: ToolOrigin::Proposed,
                turn: TurnId(1),
                idx: 0,
                call_id: "private id".into(),
                parent: None,
                tool: "private tool".into(),
                args: serde_json::Value::Null,
            },
            reason: "private reason".into(),
        };
        for blocked in [
            None,
            Some(&question),
            Some(&question),
            Some(&approval),
            None,
        ] {
            reporter.sync(&mut out, true, blocked).unwrap();
        }
        reporter.joined(Ok(&TurnOutcome::Failed("private error".into())));
        reporter.sync(&mut out, false, None).unwrap();
        reporter.sync(&mut out, false, None).unwrap();
        assert_eq!(
            out.into_inner(),
            concat!(
                "\x1b]7501;state=working:app=ion\x1b\\",
                "\x1b]7501;state=blocked:kind=question:app=ion\x1b\\",
                "\x1b]7501;state=blocked:kind=permission:app=ion\x1b\\",
                "\x1b]7501;state=working:app=ion\x1b\\",
                "\x1b]7501;state=error:app=ion\x1b\\",
            )
            .as_bytes()
        );
    }
}
