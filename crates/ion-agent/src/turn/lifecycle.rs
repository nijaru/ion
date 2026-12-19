//! Logical runs span physical turns but settle only after host work joins.
use ion_ai::Usage;
use ion_session::{Entry, PromptOrigin, Record, Seq, TurnId, TurnOutcome};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub turn: TurnId,
    pub rev: Seq,
    pub outcome: TurnOutcome,
    pub text: String,
    pub usage: Usage,
}

/// Fold physical turns without acquiring logical run custody.
/// Each TurnEnded returns the summary and resets the accumulator.
#[derive(Default)]
pub struct Output {
    text: String,
    usage: Usage,
}

impl Output {
    /// Seed only the unfinished turn from a committed history ending at the head.
    pub fn recover(records: &[Record]) -> Self {
        let mut output = Self::default();
        let tail = records
            .rsplit(|r| matches!(r.entry, Entry::TurnEnded { .. }))
            .next()
            .unwrap_or_default();
        for record in tail {
            output.push(record);
        }
        output
    }

    pub fn push(&mut self, rec: &Record) -> Option<TurnSummary> {
        match &rec.entry {
            Entry::AssistantCommitted { msg, usage, .. } => {
                self.text
                    .extend(msg.parts.iter().filter_map(ion_ai::ContentPart::text));
                if let Some(u) = usage {
                    let total = &mut self.usage;
                    total.input = total.input.saturating_add(u.input);
                    total.output = total.output.saturating_add(u.output);
                    total.cache_read = total.cache_read.saturating_add(u.cache_read);
                    total.cache_write = total.cache_write.saturating_add(u.cache_write);
                }
                None
            }
            Entry::TurnEnded { turn, outcome, .. } => Some(TurnSummary {
                turn: *turn,
                rev: rec.seq,
                outcome: outcome.clone(),
                text: std::mem::take(&mut self.text),
                usage: std::mem::take(&mut self.usage),
            }),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct Lifecycle {
    run: Option<Run>,
    output: Output,
}

struct Run {
    first: TurnId,
    last: TurnId,
    phase: Phase,
}

#[derive(PartialEq)]
enum Phase {
    Active,
    Ended { completed: bool },
    Released,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Start(TurnId),
    Continue(TurnId),
    End(TurnSummary),
}

/// Include cleanup from every physical turn since `Change::Start`.
pub enum Join {
    Pending,
    Clean,
    CleanupFailed,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Release {
    pub first: TurnId,
    pub last: TurnId,
    pub allow_follow_ups: bool,
}

pub(crate) fn continuation(previous: TurnId, entry: &Entry) -> Option<TurnId> {
    match entry {
        Entry::TurnStarted {
            turn,
            origin: PromptOrigin::Continuation,
            ..
        } if previous.0.checked_add(1) == Some(turn.0) => Some(*turn),
        _ => None,
    }
}

impl Lifecycle {
    pub fn recovered(output: Output) -> Self {
        Self { run: None, output }
    }

    /// Feed committed records in order, never proposed or uncertain writes.
    pub fn committed(&mut self, record: &Record) -> Option<Change> {
        if let Some(summary) = self.output.push(record) {
            if let Some(run) = &mut self.run
                && run.last == summary.turn
                && run.phase == Phase::Active
            {
                run.phase = Phase::Ended {
                    completed: summary.outcome == TurnOutcome::Completed,
                };
            }
            return Some(Change::End(summary));
        }
        let entry = &record.entry;
        let turn = match *entry {
            Entry::TurnStarted { turn, .. }
            | Entry::OperatorStarted { turn, .. }
            | Entry::TurnResumed {
                turn,
                generation: 2..,
                ..
            } => turn,
            _ => return None,
        };
        if let Some(run) = &mut self.run
            && matches!(run.phase, Phase::Ended { completed: true })
            && continuation(run.last, entry).is_some()
        {
            run.last = turn;
            run.phase = Phase::Active;
            return Some(Change::Continue(turn));
        }
        self.run = Some(Run {
            first: turn,
            last: turn,
            phase: Phase::Active,
        });
        Some(Change::Start(turn))
    }

    pub(super) fn active(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.phase == Phase::Active)
    }

    pub fn unsettled(&self) -> Option<TurnId> {
        self.run
            .as_ref()
            .filter(|r| r.phase != Phase::Released)
            .map(|r| r.first)
    }

    /// Retain membership after release for late subscribers until the next run.
    pub fn contains(&self, turn: TurnId) -> bool {
        self.run
            .as_ref()
            .is_some_and(|r| (r.first.0..=r.last.0).contains(&turn.0))
    }

    /// Release once, only when the last turn ended and no continuation or
    /// other host work remains outstanding.
    pub fn idle(&mut self, join: Join) -> Option<Release> {
        let run = self.run.as_mut()?;
        let Phase::Ended { completed } = run.phase else {
            return None;
        };
        let allow_follow_ups = match join {
            Join::Pending => return None,
            Join::Clean => completed,
            Join::CleanupFailed => false,
        };
        run.phase = Phase::Released;
        Some(Release {
            first: run.first,
            last: run.last,
            allow_follow_ups,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ion_ai::{Message, ModelId, ModelRef, ProviderId, Role};
    use ion_session::{Authority, WallMs};

    fn record(entry: Entry) -> Record {
        Record { seq: Seq(1), entry }
    }

    fn start(id: u64, origin: PromptOrigin) -> Entry {
        Entry::TurnStarted {
            turn: TurnId(id),
            origin,
            key: None,
            input: Message {
                role: Role::User,
                parts: vec![],
            },
            wall_ms: WallMs(1),
        }
    }

    fn end(id: u64, outcome: TurnOutcome) -> Entry {
        Entry::TurnEnded {
            turn: TurnId(id),
            outcome,
            wall_ms: WallMs(2),
        }
    }

    #[test]
    fn cleanup_failure_spans_continuations_and_releases_once() {
        let mut runs = Lifecycle::default();
        assert_eq!(
            runs.committed(&record(start(1, PromptOrigin::User))),
            Some(Change::Start(TurnId(1)))
        );
        for id in 1..=2 {
            assert_eq!(
                runs.committed(&record(end(id, TurnOutcome::Completed))),
                Some(Change::End(TurnSummary {
                    turn: TurnId(id),
                    rev: Seq(1),
                    outcome: TurnOutcome::Completed,
                    text: String::new(),
                    usage: Usage::default()
                }))
            );
            assert_eq!(runs.idle(Join::Pending), None);
            assert_eq!(
                runs.committed(&record(start(id + 1, PromptOrigin::Continuation))),
                Some(Change::Continue(TurnId(id + 1)))
            );
            assert_eq!(runs.idle(Join::Clean), None);
            assert_eq!(runs.unsettled(), Some(TurnId(1)));
        }
        runs.committed(&record(end(3, TurnOutcome::Completed)));
        assert_eq!(
            runs.idle(Join::CleanupFailed),
            Some(Release {
                first: TurnId(1),
                last: TurnId(3),
                allow_follow_ups: false,
            })
        );
        assert_eq!(runs.unsettled(), None);
        assert_eq!(runs.idle(Join::Clean), None);
        assert!((1..=3).all(|id| runs.contains(TurnId(id))));
        runs.committed(&record(start(4, PromptOrigin::User)));
        assert!(!runs.contains(TurnId(3)));
    }

    #[test]
    fn only_clean_completion_admits_dependents() {
        let mut runs = Lifecycle::default();
        for (i, outcome) in [
            TurnOutcome::Completed,
            TurnOutcome::Stopped,
            TurnOutcome::MaxTokens,
            TurnOutcome::Failed("failed".into()),
        ]
        .into_iter()
        .enumerate()
        {
            let id = i as u64 + 1;
            runs.committed(&record(start(id, PromptOrigin::User)));
            runs.committed(&record(end(id, outcome)));
            assert_eq!(runs.idle(Join::Clean).unwrap().allow_follow_ups, i == 0);
        }
    }

    #[test]
    fn passive_recovery_summarizes_partial_output_without_starting_a_run() {
        use ion_ai::{ContentPart, StopReason};

        let mut output = Output::default();
        let usage = Usage {
            input: 5,
            output: 3,
            cache_read: 2,
            cache_write: 1,
        };
        assert_eq!(
            output.push(&record(Entry::AssistantCommitted {
                turn: TurnId(7),
                attempt: ion_session::AttemptId(1),
                input_rev: Seq(0),
                msg: Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::Text("partial".into())],
                },
                stop: StopReason::ToolUse,
                usage: Some(usage),
                response_id: None,
            })),
            None
        );
        let mut runs = Lifecycle::recovered(output);
        assert_eq!(runs.unsettled(), None);
        assert_eq!(
            runs.committed(&Record {
                seq: Seq(9),
                entry: end(7, TurnOutcome::Stopped)
            }),
            Some(Change::End(TurnSummary {
                turn: TurnId(7),
                rev: Seq(9),
                outcome: TurnOutcome::Stopped,
                text: "partial".into(),
                usage,
            }))
        );
        assert_eq!(runs.idle(Join::Clean), None);
        runs.committed(&record(start(8, PromptOrigin::User)));
        let Some(Change::End(next)) = runs.committed(&record(end(8, TurnOutcome::Completed)))
        else {
            panic!("missing second summary");
        };
        assert!(next.text.is_empty());
        assert_eq!(next.usage, Usage::default());
    }

    #[test]
    fn only_recovery_acquires_custody_from_resume() {
        let resume = |generation| Entry::TurnResumed {
            turn: TurnId(7),
            generation,
            wall_ms: WallMs(1),
            authority: Authority::new(
                ModelRef {
                    provider: ProviderId("offline".into()),
                    model: ModelId("script".into()),
                },
                vec![],
                [0; 32],
            ),
        };
        let mut runs = Lifecycle::default();
        assert_eq!(runs.committed(&record(resume(1))), None);
        assert_eq!(runs.unsettled(), None);
        assert_eq!(
            runs.committed(&record(resume(2))),
            Some(Change::Start(TurnId(7)))
        );
        assert_eq!(runs.idle(Join::Clean), None);
        runs.committed(&record(end(7, TurnOutcome::Completed)));
        assert_eq!(runs.idle(Join::Clean).unwrap().first, TurnId(7));
    }
}
