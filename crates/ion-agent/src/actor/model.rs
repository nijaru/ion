use std::{
    collections::HashSet,
    future::Future,
    hash::{BuildHasher, RandomState},
    time::Duration,
};

use futures_util::StreamExt;
use ion_ai::{ContentPart, ReplaySource, Request, Response, StreamEvent, WireError};
use ion_session::{AttemptId, Event, LiveTail, RejectedCall, TurnId, TurnMachine};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{ModelProvider, PreToolCall, RuntimeProfile, ToolError, hook::ToolArgs};

use super::store::Port;

const CAP: usize = 50 * 1024;
use super::execution::authorize;

pub(super) struct Model {
    pub response: Response,
    pub rejected: Vec<RejectedCall>,
}

pub(super) fn model_event(
    p: &RuntimeProfile,
    turn: TurnId,
    attempt: AttemptId,
    out: Result<Model, WireError>,
) -> Event {
    let wall_ms = p.clock.now_wall();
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

pub(super) async fn attempt(
    p: &RuntimeProfile,
    req: Request,
    port: &Port,
    turn: TurnId,
    cancel: &CancellationToken,
) -> Result<Model, WireError> {
    // Bind preflight to the declarations actually sent, not a second projection
    // after the provider returns or a lookup in a newly staged catalog.
    let direct = p
        .tools
        .toolbox()
        .map(|_| req.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>());
    let resp = request(p, p.provider.as_ref(), req, Some((port, turn)), cancel).await?;
    if p.compaction
        .context_window
        .is_some_and(|n| ion_ai::is_silent_overflow(&resp, n))
    {
        Err(WireError::ContextOverflow(
            "provider usage exceeded the context window".into(),
        ))
    } else {
        prepare(resp, p, turn, cancel, direct.as_deref()).await
    }
}

pub(super) async fn check_request(
    p: &RuntimeProfile,
    req: &Request,
    cancel: &CancellationToken,
) -> Result<(), WireError> {
    cancelled(cancel, p.hooks.pre_model(req))
        .await?
        .map_err(|err| WireError::InvalidRequest(err.to_string()))
}

pub(super) async fn request(
    p: &RuntimeProfile,
    provider: &dyn ModelProvider,
    req: Request,
    sink: Option<(&Port, TurnId)>,
    cancel: &CancellationToken,
) -> Result<Response, WireError> {
    for retry in 0..p.retry.max_retries {
        let out = stream(provider, req.clone(), sink, cancel).await;
        let Err(err) = out else { return out };
        if !err.is_retryable() || cancel.is_cancelled() {
            return Err(err);
        }
        let delay = match err.retry_after_ms() {
            Some(ms @ 0..=60_000) => Duration::from_millis(ms),
            Some(_) => return Err(err),
            None => backoff(p.retry.initial_delay, retry),
        };
        publish(
            sink,
            &LiveTail {
                retry: Some(ion_session::transcript::RetryProgress {
                    number: retry + 1,
                    limit: p.retry.max_retries,
                    refused: matches!(err, WireError::ConnectionRefused(_)),
                }),
                ..Default::default()
            },
        )?;
        cancelled(cancel, sleep(delay)).await?;
    }
    stream(provider, req, sink, cancel).await
}

fn backoff(base: Duration, retry: u8) -> Duration {
    let cap = Duration::from_secs(8);
    let delay = base.saturating_mul(1 << retry.min(4)).min(cap);
    let jitter = RandomState::new().hash_one(retry) % 21;
    (delay + delay * jitter as u32 / 100).min(cap)
}

async fn stream(
    provider: &dyn ModelProvider,
    req: Request,
    sink: Option<(&Port, TurnId)>,
    cancel: &CancellationToken,
) -> Result<Response, WireError> {
    let run = async {
        let source = ReplaySource {
            model: req.model.clone(),
            api: provider.wire_format(),
            scope: provider.replay_scope(),
        };
        let mut events = provider.stream(req).await?;
        let mut live = LiveTail::default();
        let (mut text_room, mut reasoning_room) = (CAP, CAP);
        let mut tools = HashSet::new();
        let mut at = Instant::now();
        let mut dirty = false;
        loop {
            // A buffered or custom provider can stay ready indefinitely. Give
            // the session actor a chance to request stop and the outer select
            // a chance to observe it, even when no live preview is published.
            tokio::task::consume_budget().await;
            let ev = tokio::select! {
                biased;
                () = sleep_until(at), if dirty => {
                    publish(sink, &live)?;
                    dirty = false;
                    at = Instant::now() + Duration::from_millis(16);
                    continue;
                }
                ev = events.next() => ev,
            };
            let Some(ev) = ev else { break };
            dirty |= match ev? {
                StreamEvent::Done(mut resp) => {
                    resp.bind_replay(&source);
                    return Ok(resp);
                }
                _ if sink.is_none() => continue,
                StreamEvent::TextDelta(text) => append(&mut live.text, &text, &mut text_room),
                StreamEvent::ReasoningDelta(text) => {
                    append(&mut live.reasoning, &text, &mut reasoning_room)
                }
                StreamEvent::ToolCallDelta {
                    id,
                    name: Some(name),
                    ..
                } if tools.len() < 256 && name.len() <= 256 && id.len() <= 256 => {
                    if !tools.insert(id) {
                        continue;
                    }
                    live.active_tools.push(ion_session::ActiveTool::new(name));
                    true
                }
                StreamEvent::ToolCallDelta { .. } => continue,
            };
        }
        Err(WireError::TruncatedStream(
            "model stream ended without Done".into(),
        ))
    };
    cancelled(cancel, run).await?
}

fn publish(sink: Option<(&Port, TurnId)>, live: &LiveTail) -> Result<(), WireError> {
    if let Some((port, turn)) = sink {
        port.try_live(turn, live)
            .map_err(|err| WireError::Transport(err.to_string()))?;
    }
    Ok(())
}

async fn prepare(
    mut resp: Response,
    p: &RuntimeProfile,
    turn: TurnId,
    cancel: &CancellationToken,
    direct: Option<&[String]>,
) -> Result<Model, WireError> {
    let mut rejected = Vec::new();
    if TurnMachine::tool_batch(&resp, cancel.is_cancelled())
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
            let idx =
                u16::try_from(i).map_err(|_| WireError::Protocol("tool batch too large".into()))?;
            if direct.is_some_and(|names| names.binary_search(name).is_err()) {
                let reason = if p.tools.spec(name).is_some() {
                    "tool not declared for direct calls; invoke it via toolbox"
                } else {
                    "tool not declared for direct calls"
                };
                rejected.push(RejectedCall {
                    idx,
                    reason: reason.into(),
                });
                continue;
            }
            let call = PreToolCall::new(turn, idx, id.clone(), None, name.clone(), args.clone());
            match authorize(p, call, cancel, ToolArgs::Fresh).await {
                Err(ToolError::Cancelled) => {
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
                Err(err) => {
                    let reason = err.to_string();
                    rejected.push(RejectedCall {
                        idx,
                        reason: reason[..reason.floor_char_boundary(CAP)].into(),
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

pub(super) async fn cancelled<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = T>,
) -> Result<T, WireError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(WireError::Transport("model work cancelled".into())),
        out = fut => Ok(out),
    }
}

fn append(out: &mut String, text: &str, room: &mut usize) -> bool {
    let n = text.floor_char_boundary(*room);
    // A shorter later delta must not fill a gap left by a split code point.
    *room = room.saturating_sub(text.len());
    out.push_str(&text[..n]);
    n != 0
}
