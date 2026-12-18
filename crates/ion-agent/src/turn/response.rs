use ion_ai::{ContentPart, Request, Response, WireError};
use ion_session::{AttemptId, Event, OccurrenceId, RejectedCall, TurnId, TurnMachine, WallMs};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct PreToolCall {
    pub turn: TurnId,
    pub idx: u16,
    pub call_id: String,
    pub parent: Option<OccurrenceId>,
    pub tool: String,
    pub args: Value,
}

impl PreToolCall {
    pub fn new(
        turn: TurnId,
        idx: u16,
        call_id: String,
        parent: Option<OccurrenceId>,
        tool: String,
        args: Value,
    ) -> Self {
        Self {
            turn,
            idx,
            call_id,
            parent,
            tool,
            args,
        }
    }
}

pub enum Refusal {
    Cancelled,
    Denied(String),
}

/// A response that passed preflight against the declarations captured at delivery.
/// Only a sent request can produce one, and its decisions cannot be edited.
pub struct Model {
    response: Response,
    rejected: Vec<RejectedCall>,
}

pub(super) fn model_event(
    wall_ms: WallMs,
    turn: TurnId,
    attempt: AttemptId,
    out: Result<Model, WireError>,
) -> Event {
    match out {
        Ok(model) => Event::ModelDone {
            turn,
            attempt,
            resp: model.response,
            rejected: model.rejected,
            wall_ms,
        },
        Err(err) => Event::ModelFailed {
            turn,
            attempt,
            err,
            wall_ms,
        },
    }
}

/// Frozen before transport. Catalog changes while waiting for a response
/// cannot make an undeclared direct call executable.
pub struct SentRequest {
    turn: TurnId,
    direct: std::collections::BTreeSet<String>,
    window: Option<u64>,
}

impl SentRequest {
    pub fn turn(&self) -> TurnId {
        self.turn
    }

    pub(super) fn new(turn: TurnId, req: &Request, window: Option<u64>) -> Self {
        Self {
            turn,
            direct: req.tools.iter().map(|tool| tool.name.clone()).collect(),
            window,
        }
    }

    /// Check the actual direct declarations before consulting policy or invoking hooks.
    /// Hosted authorizers may borrow local state across waits; no executor is required.
    pub async fn prepare<F: Future<Output = Result<Value, Refusal>>>(
        self,
        mut resp: Response,
        cancelled: bool,
        nested: impl Fn(&str) -> bool,
        mut authorize: impl FnMut(PreToolCall) -> F,
    ) -> Result<Model, WireError> {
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
        if TurnMachine::tool_batch(&resp, cancelled)
            .map_err(|err| WireError::Protocol(err.into()))?
            .is_some_and(|n| n > 0)
        {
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
                    let reason = if nested(name) {
                        "tool not declared for direct calls; invoke it via toolbox"
                    } else {
                        "unknown tool"
                    };
                    rejected.push(RejectedCall {
                        idx,
                        reason: reason.into(),
                    });
                    continue;
                }
                let call =
                    PreToolCall::new(self.turn, idx, id.clone(), None, name.clone(), args.clone());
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
            response: resp,
            rejected,
        })
    }
}
