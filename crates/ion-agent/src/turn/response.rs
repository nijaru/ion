use super::{RetryPolicy, Room, driver::Attempt};
use ion_ai::{ContentPart, Request, Response, WireError};
use ion_session::{AttemptId, OccurrenceId, RejectedCall, TurnId, TurnMachine};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc};

// Turn and attempt numbers can coincide across sessions and redeliveries.
// Keep this allocation alive until the worker returns, even on local hosts.
pub(super) struct Origin {
    pub turn: TurnId,
    pub attempt: AttemptId,
}

impl Origin {
    pub(super) fn accept(self: &Arc<Self>, model: Model) -> Result<Model, WireError> {
        if !Arc::ptr_eq(self, &model.origin) {
            return Err(WireError::Protocol(
                "response belongs to a different delivery".into(),
            ));
        }
        Ok(model)
    }
}

/// Determined by the host, never by a tool name or provider-supplied ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOrigin {
    /// A new model call or a nested call from another tool.
    Proposed,
    /// A direct operator action with already recorded arguments.
    Operator,
    /// Rechecking a recorded tool intent during recovery.
    Replay,
}

#[derive(Debug, Clone)]
pub struct PreToolCall {
    pub origin: ToolOrigin,
    pub turn: TurnId,
    pub idx: u16,
    pub call_id: String,
    pub parent: Option<OccurrenceId>,
    pub tool: String,
    pub args: Value,
}

pub enum Refusal {
    Cancelled,
    Denied(String),
}

/// Only successful preflight releases the allowance for this attempt.
pub struct Model {
    pub(super) origin: Arc<Origin>,
    pub(super) response: Response,
    pub(super) rejected: Vec<RejectedCall>,
    pub(super) facts: Vec<ion_session::ToolFacts>,
    pub(super) room: Room,
}

impl Model {
    /// Describe the exact post-preflight arguments, including rejected calls.
    pub fn describe(mut self, describe: impl Fn(&str, &Value) -> ion_session::ToolFacts) -> Self {
        let calls = self.response.parts.iter().filter_map(|part| match part {
            ContentPart::ToolCall { name, args, .. } => Some((name, args)),
            _ => None,
        });
        for (fact, (name, args)) in self.facts.iter_mut().zip(calls) {
            *fact = describe(name, args);
        }
        self
    }
}

/// Only successful transport releases the matching preflight snapshot.
pub struct Delivery {
    req: Request,
    origin: Arc<Origin>,
    window: Option<u64>,
    room: Room,
    retry: RetryPolicy,
}

impl Delivery {
    pub(super) fn new(attempt: &Attempt, req: Request, room: Room) -> Self {
        Self {
            req,
            origin: Arc::new(Origin {
                turn: attempt.turn,
                attempt: attempt.id,
            }),
            window: attempt.config.window,
            room,
            retry: attempt.config.retry,
        }
    }

    pub fn turn(&self) -> TurnId {
        self.origin.turn
    }

    pub(super) fn origin(&self) -> Arc<Origin> {
        self.origin.clone()
    }

    pub async fn execute<S, W>(
        self,
        send: impl FnMut(Arc<Request>) -> S,
        wait: impl FnMut(ion_session::transcript::RetryProgress, std::time::Duration) -> W,
        cancelled: impl Fn() -> bool,
    ) -> Result<Delivered, WireError>
    where
        S: Future<Output = Result<Response, WireError>>,
        W: Future<Output = Result<(), WireError>>,
    {
        // Freeze direct declarations before handing the request to transport.
        let direct = self
            .req
            .tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let inactive = self
            .req
            .inactive_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let response = self.retry.request(self.req, send, wait, cancelled).await?;
        Ok(Delivered {
            origin: self.origin,
            window: self.window,
            room: self.room,
            direct,
            inactive,
            response,
        })
    }
}

/// The transport reply and the declarations actually offered to the provider.
pub struct Delivered {
    origin: Arc<Origin>,
    window: Option<u64>,
    room: Room,
    direct: BTreeSet<String>,
    inactive: BTreeSet<String>,
    response: Response,
}

impl Delivered {
    /// Check the actual direct declarations before consulting policy or invoking hooks.
    /// Hosted authorizers may borrow local state across waits; no executor is required.
    pub async fn prepare<F: Future<Output = Result<Value, Refusal>>>(
        self,
        cancelled: bool,
        mut authorize: impl FnMut(PreToolCall) -> F,
    ) -> Result<Model, WireError> {
        let mut resp = self.response;
        if self
            .window
            .is_some_and(|n| ion_ai::is_silent_overflow(&resp, n))
        {
            return Err(WireError::ContextOverflow(
                "provider usage exceeded the context window".into(),
            ));
        }
        // A stop can race the provider's final chunk. Keep displayable text,
        // never a callable part that skipped authorization.
        if cancelled {
            resp.parts.retain(|part| part.text().is_some());
        }
        let mut rejected = Vec::new();
        let count = TurnMachine::tool_batch(&resp, cancelled)
            .map_err(|err| WireError::Protocol(err.into()))?
            .unwrap_or_default();
        if count > 0 {
            let calls = resp.parts.iter_mut().filter_map(|part| match part {
                ContentPart::ToolCall {
                    id,
                    name,
                    args,
                    replay,
                } => Some((id, name, args, replay)),
                _ => None,
            });
            for (i, (id, name, args, replay)) in calls.enumerate() {
                let idx = u16::try_from(i)
                    .map_err(|_| WireError::Protocol("tool batch too large".into()))?;
                if !self.direct.contains(name) {
                    let reason = if self.inactive.contains(name) {
                        "tool disabled for this request; choose an enabled tool"
                    } else {
                        "unknown tool; check the current tool names"
                    };
                    rejected.push(RejectedCall {
                        idx,
                        reason: reason.into(),
                    });
                    continue;
                }
                let call = PreToolCall {
                    origin: ToolOrigin::Proposed,
                    turn: self.origin.turn,
                    idx,
                    call_id: id.clone(),
                    parent: None,
                    tool: name.clone(),
                    args: args.clone(),
                };
                match authorize(call).await {
                    Err(Refusal::Cancelled) => {
                        return Err(WireError::Transport("model work cancelled".into()));
                    }
                    Ok(out) => {
                        if out != *args {
                            // Neither provider ID names the normalized call. Keep
                            // the call_id for pairing, then replay the full input.
                            resp.response_id = None;
                            *replay = None;
                            *args = out;
                        }
                    }
                    Err(Refusal::Denied(reason)) => {
                        rejected.push(RejectedCall {
                            idx,
                            reason: reason[..reason.floor_char_boundary(super::VIEW_LIMIT)].into(),
                        });
                    }
                }
            }
        }
        Ok(Model {
            origin: self.origin,
            room: self.room,
            response: resp,
            // Hosts without a describer record neutral facts, not legacy guesses.
            facts: vec![ion_session::ToolFacts::Other; count],
            rejected,
        })
    }
}
