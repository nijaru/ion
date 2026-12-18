//! Logical runs span physical turns but settle only after host work joins.
use ion_session::{Entry, PromptOrigin, TurnId, TurnOutcome};

#[derive(Default)]
pub struct Lifecycle {
    run: Option<Run>,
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
    End,
    None,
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
    /// Feed committed entries in order, never proposed or uncertain writes.
    pub fn committed(&mut self, entry: &Entry) -> Change {
        let turn = match *entry {
            Entry::TurnStarted { turn, .. }
            | Entry::OperatorStarted { turn, .. }
            | Entry::TurnResumed {
                turn,
                generation: 2..,
                ..
            } => turn,
            Entry::TurnEnded {
                turn, ref outcome, ..
            } => {
                if let Some(run) = &mut self.run
                    && run.last == turn
                    && run.phase == Phase::Active
                {
                    run.phase = Phase::Ended {
                        completed: *outcome == TurnOutcome::Completed,
                    };
                }
                return Change::End;
            }
            _ => return Change::None,
        };
        if let Some(run) = &mut self.run
            && matches!(run.phase, Phase::Ended { completed: true })
            && continuation(run.last, entry).is_some()
        {
            run.last = turn;
            run.phase = Phase::Active;
            return Change::Continue(turn);
        }
        self.run = Some(Run {
            first: turn,
            last: turn,
            phase: Phase::Active,
        });
        Change::Start(turn)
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
            runs.committed(&start(1, PromptOrigin::User)),
            Change::Start(TurnId(1))
        );
        for id in 1..=2 {
            assert_eq!(
                runs.committed(&end(id, TurnOutcome::Completed)),
                Change::End
            );
            assert_eq!(runs.idle(Join::Pending), None);
            assert_eq!(
                runs.committed(&start(id + 1, PromptOrigin::Continuation)),
                Change::Continue(TurnId(id + 1))
            );
            assert_eq!(runs.idle(Join::Clean), None);
            assert_eq!(runs.unsettled(), Some(TurnId(1)));
        }
        runs.committed(&end(3, TurnOutcome::Completed));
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
        runs.committed(&start(4, PromptOrigin::User));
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
            runs.committed(&start(id, PromptOrigin::User));
            runs.committed(&end(id, outcome));
            assert_eq!(runs.idle(Join::Clean).unwrap().allow_follow_ups, i == 0);
        }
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
        assert_eq!(runs.committed(&resume(1)), Change::None);
        assert_eq!(runs.unsettled(), None);
        assert_eq!(runs.committed(&resume(2)), Change::Start(TurnId(7)));
        assert_eq!(runs.idle(Join::Clean), None);
        runs.committed(&end(7, TurnOutcome::Completed));
        assert_eq!(runs.idle(Join::Clean).unwrap().first, TurnId(7));
    }
}
