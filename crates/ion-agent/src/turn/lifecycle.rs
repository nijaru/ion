//! Logical runs span physical turns but settle only after host work joins.
use ion_ai::Usage;
use ion_session::{Entry, PromptOrigin, Record, Seq, ToolStatus, TurnId, TurnOutcome};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub turn: TurnId,
    pub rev: Seq,
    pub outcome: TurnOutcome,
    /// The result of an explicit operator command, never an intermediate model tool.
    pub operator_status: Option<ToolStatus>,
    pub agent_error: Option<ion_session::AgentErrorKind>,
    pub text: String,
    /// UTF-8 byte offset of the last assistant message, if it did not call tools.
    pub answer_start: Option<usize>,
    /// First successful terminal result in the final batch, independent of clipped text.
    pub reply: Option<serde_json::Value>,
    pub usage: Usage,
}

impl TurnSummary {
    /// Completing an operator turn means the observation is durable. Only a
    /// confirmed success can release work that depends on the command.
    pub fn succeeded(&self) -> bool {
        self.outcome == TurnOutcome::Completed
            && matches!(self.operator_status, None | Some(ToolStatus::Ok))
    }

    /// The answer alone, without narration from earlier tool rounds.
    /// Check the turn outcome separately: the answer may be incomplete.
    pub fn final_text(&self) -> Option<&str> {
        self.text
            .get(self.answer_start?..)
            .filter(|s| !s.is_empty())
    }
}

/// Fold physical turns without acquiring logical run custody.
/// Each TurnEnded returns the summary and resets the accumulator.
#[derive(Default)]
pub struct Output {
    operator_status: Option<ToolStatus>,
    agent_error: Option<ion_session::AgentErrorKind>,
    text: String,
    answer_start: Option<usize>,
    reply: Option<serde_json::Value>,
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
                // A correction can supersede a reply from the previous batch.
                self.reply = None;
                self.answer_start = (!msg
                    .parts
                    .iter()
                    .any(|p| matches!(p, ion_ai::ContentPart::ToolCall { .. })))
                .then_some(self.text.len());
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
            Entry::OperatorStarted { .. } => {
                self.operator_status = Some(ToolStatus::Unknown);
                None
            }
            Entry::ToolResult {
                evidence, status, ..
            } => {
                if self.operator_status.is_some() {
                    self.operator_status = Some(*status);
                }
                if self.reply.is_none() {
                    self.reply = evidence.reply().cloned();
                }
                None
            }
            // A corrective attempt supersedes the prior batch even if it
            // terminates without an AssistantCommitted record.
            Entry::ModelAborted { .. } | Entry::AgentInterrupted { .. } => {
                self.reply = None;
                None
            }
            Entry::AgentSetupFailed { reason, .. } => {
                self.reply = None;
                self.agent_error = Some(*reason);
                None
            }
            Entry::TurnEnded { turn, outcome, .. } => Some(TurnSummary {
                operator_status: self.operator_status.take(),
                agent_error: self.agent_error.take(),
                turn: *turn,
                rev: rec.seq,
                outcome: outcome.clone(),
                text: std::mem::take(&mut self.text),
                answer_start: self.answer_start.take(),
                reply: self.reply.take(),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Succession {
    Inherit,
    Acquire,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Start(TurnId),
    Resume(TurnId),
    Continue {
        ended: TurnSummary,
        next: TurnId,
        succession: Succession,
    },
    End(TurnSummary),
}

/// Include cleanup from every physical turn since acquiring the run.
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

pub(crate) fn continuation(ended: &TurnSummary, entry: &Entry) -> Option<TurnId> {
    match entry {
        Entry::TurnStarted {
            turn,
            origin: PromptOrigin::Continuation,
            ..
        } if ended.outcome == TurnOutcome::Completed
            && ended.turn.0.checked_add(1) == Some(turn.0) =>
        {
            Some(*turn)
        }
        _ => None,
    }
}

impl Lifecycle {
    pub fn recovered(output: Output) -> Self {
        Self { run: None, output }
    }

    /// Install exactly one acknowledged commit. A later start cannot extend it.
    pub fn committed(&mut self, records: &[Record]) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut records = records.iter().peekable();
        while let Some(record) = records.next() {
            if let Some(ended) = self.output.push(record) {
                let active = self
                    .run
                    .as_mut()
                    .filter(|run| run.last == ended.turn && run.phase == Phase::Active);
                if let Some(next) = records.peek().and_then(|r| continuation(&ended, &r.entry)) {
                    records.next();
                    let succession = if let Some(run) = active {
                        run.last = next;
                        Succession::Inherit
                    } else {
                        // Passive recovery owns only the newly admitted work.
                        self.start(next);
                        Succession::Acquire
                    };
                    changes.push(Change::Continue {
                        ended,
                        next,
                        succession,
                    });
                } else {
                    if let Some(run) = active {
                        run.phase = Phase::Ended {
                            completed: ended.succeeded(),
                        };
                    }
                    changes.push(Change::End(ended));
                }
                continue;
            }
            match record.entry {
                Entry::TurnStarted { turn, .. } | Entry::OperatorStarted { turn, .. } => {
                    self.start(turn);
                    changes.push(Change::Start(turn));
                }
                Entry::TurnResumed {
                    turn,
                    generation: 2..,
                    ..
                } => {
                    self.start(turn);
                    changes.push(Change::Resume(turn));
                }
                _ => {}
            }
        }
        changes
    }

    fn start(&mut self, turn: TurnId) {
        self.run = Some(Run {
            first: turn,
            last: turn,
            phase: Phase::Active,
        });
    }

    pub(super) fn active(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.phase == Phase::Active)
    }

    /// Physical target for new input; waiters identify the run by its first turn.
    pub fn current(&self) -> Option<TurnId> {
        self.run
            .as_ref()
            .filter(|r| r.phase == Phase::Active)
            .map(|r| r.last)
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
    fn only_adjacent_completed_successors_in_one_commit_continue() {
        let mut runs = Lifecycle::default();
        runs.committed(&[record(start(1, PromptOrigin::default()))]);
        let ended = record(end(1, TurnOutcome::Completed));
        let next = record(start(2, PromptOrigin::Continuation));
        assert!(matches!(
            runs.committed(std::slice::from_ref(&ended)).as_slice(),
            [Change::End(_)]
        ));
        assert_eq!(runs.idle(Join::Pending), None);
        assert_eq!(
            runs.committed(std::slice::from_ref(&next)),
            [Change::Start(TurnId(2))]
        );
        assert_eq!(runs.unsettled(), Some(TurnId(2)));

        for records in [
            vec![record(end(1, TurnOutcome::Stopped)), next.clone()],
            vec![ended.clone(), record(start(2, PromptOrigin::default()))],
            vec![ended.clone(), record(start(3, PromptOrigin::Continuation))],
            vec![
                ended,
                record(Entry::ModelSelected {
                    peer_id: None,
                    model: ModelRef {
                        provider: ProviderId("offline".into()),
                        model: ModelId("script".into()),
                    },
                }),
                next,
            ],
        ] {
            let mut runs = Lifecycle::default();
            runs.committed(&[record(start(1, PromptOrigin::default()))]);
            assert!(matches!(
                runs.committed(&records).as_slice(),
                [Change::End(_), Change::Start(_)]
            ));
        }
    }

    #[test]
    fn passive_continuation_acquires_the_successor() {
        let mut runs = Lifecycle::recovered(Output::default());
        let changes = runs.committed(&[
            record(end(7, TurnOutcome::Completed)),
            record(start(8, PromptOrigin::Continuation)),
        ]);
        assert!(matches!(
            changes.as_slice(),
            [Change::Continue {
                next: TurnId(8),
                succession: Succession::Acquire,
                ..
            }]
        ));
        assert_eq!(runs.unsettled(), Some(TurnId(8)));
        runs.committed(&[record(end(8, TurnOutcome::Completed))]);
        assert_eq!(runs.idle(Join::Clean).unwrap().first, TurnId(8));
    }

    #[test]
    fn cleanup_failure_spans_continuations_and_releases_once() {
        let mut runs = Lifecycle::default();
        assert_eq!(
            runs.committed(&[record(start(1, PromptOrigin::default()))]),
            [Change::Start(TurnId(1))]
        );
        for id in 1..=2 {
            let changes = runs.committed(&[
                record(end(id, TurnOutcome::Completed)),
                record(start(id + 1, PromptOrigin::Continuation)),
            ]);
            assert_eq!(
                changes,
                [Change::Continue {
                    ended: TurnSummary {
                        operator_status: None,
                        agent_error: None,
                        turn: TurnId(id),
                        rev: Seq(1),
                        outcome: TurnOutcome::Completed,
                        text: String::new(),
                        answer_start: None,
                        reply: None,
                        usage: Usage::default(),
                    },
                    next: TurnId(id + 1),
                    succession: Succession::Inherit,
                }]
            );
            assert_eq!(runs.idle(Join::Clean), None);
            assert_eq!(runs.unsettled(), Some(TurnId(1)));
        }
        runs.committed(&[record(end(3, TurnOutcome::Completed))]);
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
        runs.committed(&[record(start(4, PromptOrigin::default()))]);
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
            runs.committed(&[record(start(id, PromptOrigin::default()))]);
            runs.committed(&[record(end(id, outcome))]);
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
                facts: vec![],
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
            runs.committed(&[Record {
                seq: Seq(9),
                entry: end(7, TurnOutcome::Stopped)
            }]),
            [Change::End(TurnSummary {
                operator_status: None,
                agent_error: None,
                turn: TurnId(7),
                rev: Seq(9),
                outcome: TurnOutcome::Stopped,
                text: "partial".into(),
                answer_start: Some(0),
                reply: None,
                usage,
            })]
        );
        assert_eq!(runs.idle(Join::Clean), None);
        runs.committed(&[record(start(8, PromptOrigin::default()))]);
        let changes = runs.committed(&[record(end(8, TurnOutcome::Completed))]);
        let [Change::End(next)] = changes.as_slice() else {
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
        assert!(runs.committed(&[record(resume(1))]).is_empty());
        assert_eq!(runs.unsettled(), None);
        // Resume can resolve the last pending tool and admit its promised
        // continuation in the same commit. The recovery receipt targets 7.
        let changes = runs.committed(&[
            record(resume(2)),
            record(end(7, TurnOutcome::Completed)),
            record(start(8, PromptOrigin::Continuation)),
        ]);
        assert!(matches!(
            changes.as_slice(),
            [
                Change::Resume(TurnId(7)),
                Change::Continue {
                    next: TurnId(8),
                    succession: Succession::Inherit,
                    ..
                }
            ]
        ));
        assert_eq!(runs.unsettled(), Some(TurnId(7)));
        assert_eq!(runs.idle(Join::Clean), None);
        runs.committed(&[record(end(8, TurnOutcome::Completed))]);
        let release = runs.idle(Join::Clean).unwrap();
        assert_eq!((release.first, release.last), (TurnId(7), TurnId(8)));
    }
}
