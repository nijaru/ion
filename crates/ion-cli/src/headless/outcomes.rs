//! Bounded JSONL projection of reliable controller updates, not an input queue.
use ion_app::{ControlUpdate, OperationOutcome};
use ion_core::{AgentError, InputStatus};
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
enum PromptOutcome {
    Settled {
        turn: u64,
        status: TurnStatus,
        stop_requested: bool,
    },
    Returned {
        reason: &'static str,
    },
    Unresolved {
        input_status: InputStatus,
    },
}

/// Indexed by original operand order. Allocate only after the whole batch has
/// passed local admission, which bounds its size. A still-empty slot has no
/// reliable result; never infer a definite refusal from it.
#[derive(Default, Serialize)]
#[serde(transparent)]
pub(super) struct Outcomes(Vec<Option<PromptOutcome>>);

impl Outcomes {
    pub(super) fn new(admitted: usize) -> Self {
        Self(vec![None; admitted])
    }

    pub(super) fn unresolved(&self) -> bool {
        self.0
            .iter()
            .any(|outcome| matches!(outcome, None | Some(PromptOutcome::Unresolved { .. })))
    }

    /// Main-drive and close-time updates provide exactly the same facts.
    pub(super) fn observe(&mut self, update: ControlUpdate<usize>) -> ControlUpdate<usize> {
        match &update {
            ControlUpdate::Settled(settlement) => {
                if let OperationOutcome::Turn(result) = &settlement.outcome {
                    let status = match result {
                        Ok(_) => TurnStatus::Completed,
                        Err(AgentError::Cancelled) => TurnStatus::Cancelled,
                        Err(_) => TurnStatus::Failed,
                    };
                    for accepted in &settlement.accepted {
                        self.0[accepted.metadata] = Some(PromptOutcome::Settled {
                            turn: accepted.acceptance.turn,
                            status,
                            stop_requested: settlement.stop_requested,
                        });
                    }
                }
            }
            ControlUpdate::Returned(input) => {
                self.0[input.metadata] = Some(PromptOutcome::Returned {
                    reason: crate::agent_events::return_reason(&input.reason),
                });
            }
            ControlUpdate::Unresolved(input) => {
                self.0[input.metadata] = Some(PromptOutcome::Unresolved {
                    input_status: input.receipt.status(),
                });
            }
            _ => {}
        }
        update
    }
}
