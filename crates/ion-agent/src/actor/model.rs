use std::{collections::HashSet, future::Future, time::Duration};

use futures_util::StreamExt;
use ion_ai::{ReplaySource, Request, Response, StreamEvent, WireError};
use ion_session::{LiveTail, TurnId};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelProvider, RuntimeProfile, ToolError,
    turn::{Model, Refusal, driver::Delivery},
};

use super::store::Port;
use std::sync::{Arc, OnceLock};

const CAP: usize = 50 * 1024;
use super::execution::authorize;

pub(super) async fn attempt(
    p: &RuntimeProfile,
    session: &ion_session::SessionId,
    delivery: Delivery,
    port: &Port,
    cancel: &CancellationToken,
) -> Result<(Model, Option<crate::Notice>), WireError> {
    let provider = p
        .backend
        .provider()
        .ok_or_else(|| WireError::InvalidRequest("Expected model route".into()))?;
    let timing = OnceLock::new();
    let sink = Some((port, delivery.turn()));
    let delivered = delivery
        .execute(
            |req| stream(provider, req, sink, cancel, Some(&timing)),
            |progress, delay| async move {
                publish(
                    sink,
                    &LiveTail {
                        retry: Some(progress),
                        ..Default::default()
                    },
                )?;
                cancelled(cancel, sleep(delay)).await
            },
            || cancel.is_cancelled(),
        )
        .await?;
    let model = delivered
        .prepare(cancel.is_cancelled(), |call| async move {
            authorize(p, session, call, cancel)
                .await
                .map_err(|err| match err {
                    ToolError::Cancelled => Refusal::Cancelled,
                    other => Refusal::Denied(other.to_string()),
                })
        })
        .await?;
    Ok((
        model.describe(|name, args| p.tools.facts(name, args)),
        timing.into_inner(),
    ))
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

pub(super) async fn summarize(
    p: &RuntimeProfile,
    provider: &dyn ModelProvider,
    req: Request,
    cancel: &CancellationToken,
) -> Result<Response, WireError> {
    p.retry
        .request(
            req,
            |req| stream(provider, req, None, cancel, None),
            |_, delay| cancelled(cancel, sleep(delay)),
            || cancel.is_cancelled(),
        )
        .await
}

async fn stream(
    provider: &dyn ModelProvider,
    req: Arc<Request>,
    sink: Option<(&Port, TurnId)>,
    cancel: &CancellationToken,
    timing: Option<&OnceLock<crate::Notice>>,
) -> Result<Response, WireError> {
    let run = async {
        let source = ReplaySource {
            model: req.model.clone(),
            api: provider.wire_format(),
            scope: provider.replay_scope(),
        };
        let started = Instant::now();
        let mut first = None;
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
            let ev = ev?;
            if first.is_none()
                && timing.is_some()
                && match &ev {
                    StreamEvent::TextDelta(s) | StreamEvent::ReasoningDelta(s) => !s.is_empty(),
                    StreamEvent::ToolCallDelta {
                        name, args_delta, ..
                    } => name.as_ref().is_some_and(|n| !n.is_empty()) || !args_delta.is_empty(),
                    StreamEvent::Done(_) => false,
                }
            {
                first = Some(Instant::now());
            }
            dirty |= match ev {
                StreamEvent::Done(mut resp) => {
                    if let (Some(first), Some(timing), Some((_, turn))) = (first, timing, sink) {
                        let _ = timing.set(crate::Notice::StreamTiming {
                            turn,
                            first: first - started,
                            generation: first.elapsed(),
                        });
                    }
                    resp.bind_replay(&source);
                    return Ok(resp);
                }
                _ if sink.is_none() => continue,
                StreamEvent::TextDelta(text) => append(
                    &mut live.text,
                    &text,
                    &mut text_room,
                    &mut live.preview_limited,
                ),
                StreamEvent::ReasoningDelta(text) => append(
                    &mut live.reasoning,
                    &text,
                    &mut reasoning_room,
                    &mut live.preview_limited,
                ),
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
            .map_err(|err| WireError::Protocol(err.to_string()))?;
    }
    Ok(())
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

fn append(out: &mut String, text: &str, room: &mut usize, limited: &mut bool) -> bool {
    let n = text.floor_char_boundary(*room);
    // A shorter later delta must not fill a gap left by a split code point.
    *room = room.saturating_sub(text.len());
    out.push_str(&text[..n]);
    // A delta arriving just after an exact fit changes only the notice.
    let changed = n != 0 || (!*limited && n < text.len());
    *limited |= n < text.len();
    changed
}
