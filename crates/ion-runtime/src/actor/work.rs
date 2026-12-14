use std::{
    collections::HashSet,
    future::Future,
    hash::{BuildHasher, RandomState},
    sync::Arc,
    time::Duration,
};

use futures_util::{FutureExt, StreamExt};
use ion_core::{AttemptId, Event, LiveTail, RejectedCall, ToolStatus, TurnId};
use ion_wire::{ContentPart, ReplaySource, Request, Response, StopReason, StreamEvent, WireError};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    ModelProvider, PostToolCall, PreToolCall, RuntimeProfile, TOOL_IMAGE_BYTES, ToolContext,
    ToolError, ToolOutput, hook::ToolArgs,
};

use super::store::Port;

pub(super) const CAP: usize = 50 * 1024;
const DIAGNOSTIC_BYTES: usize = 512;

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

pub(super) struct Call {
    pub generation: u64,
    pub occ: ion_core::OccurrenceId,
    pub call_id: String,
    pub tool: String,
    pub admission: Admission,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Approved,
    Operator,
    Recorded,
    Retry,
}

impl Call {
    pub(super) fn not_started(&self, err: ToolError) -> ToolDone {
        // Not running a retry tells us nothing about the original effect.
        if self.admission == Admission::Retry {
            failed(ToolError::Unknown(format!("Retry not run: {err}")))
        } else if matches!(err, ToolError::Cancelled) {
            ToolDone::skipped()
        } else {
            failed(err)
        }
    }
}

pub(super) struct ToolDone {
    pub status: ToolStatus,
    pub out: ToolOutput,
    pub cleanup: Option<String>,
    pub compact: Option<ion_core::CompactRequest>,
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
    let resp = model(p, p.provider.as_ref(), req, Some((port, turn)), cancel).await?;
    if p.compaction
        .context_window
        .is_some_and(|n| ion_wire::is_silent_overflow(&resp, n))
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

pub(super) async fn model(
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
        publish(sink, &LiveTail::default()).await?;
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
        let mut tools = HashSet::new();
        let mut at = Instant::now();
        let mut dirty = false;
        loop {
            let ev = tokio::select! {
                biased;
                () = sleep_until(at), if dirty => {
                    publish(sink, &live).await?;
                    dirty = false;
                    at = Instant::now() + Duration::from_millis(16);
                    continue;
                }
                ev = events.next() => ev,
            };
            let Some(ev) = ev else { break };
            match ev? {
                StreamEvent::TextDelta(text) => append(&mut live.text, &text),
                StreamEvent::ReasoningDelta(text) => append(&mut live.reasoning, &text),
                StreamEvent::ToolCallDelta {
                    id,
                    name: Some(name),
                    ..
                } => {
                    if tools.len() < 256 && name.len() <= 256 && id.len() <= 256 && tools.insert(id)
                    {
                        live.active_tools.push(ion_core::ActiveTool::new(name));
                    }
                }
                StreamEvent::ToolCallDelta { .. } => continue,
                StreamEvent::Done(mut resp) => {
                    resp.bind_replay(&source);
                    return Ok(resp);
                }
            }
            dirty = sink.is_some();
        }
        Err(WireError::TruncatedStream(
            "model stream ended without Done".into(),
        ))
    };
    cancelled(cancel, run).await?
}

async fn publish(sink: Option<(&Port, TurnId)>, live: &LiveTail) -> Result<(), WireError> {
    if let Some((port, turn)) = sink {
        port.try_live(turn, live.clone())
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
    if !cancel.is_cancelled() && matches!(resp.stop, StopReason::EndTurn | StopReason::ToolUse) {
        ion_core::validate_tool_batch(&resp.parts)
            .map_err(|err| WireError::Protocol(err.into()))?;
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

async fn cancelled<T>(
    cancel: &CancellationToken,
    fut: impl Future<Output = T>,
) -> Result<T, WireError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(WireError::Transport("model work cancelled".into())),
        out = fut => Ok(out),
    }
}

pub(super) async fn authorize(
    p: &RuntimeProfile,
    call: PreToolCall,
    cancel: &CancellationToken,
    mode: ToolArgs,
) -> Result<serde_json::Value, ToolError> {
    if let Some(tool) = p.tools.get(&call.tool)
        && !tool.supports_policy(&p.policy)
    {
        return Err(ToolError::Denied(format!(
            "tool {} does not support the execution policy",
            call.tool
        )));
    }
    cancelled(
        cancel,
        p.hooks
            .check_tool(call, &p.tools, p.approval.as_deref(), mode),
    )
    .await
    .map_err(|_| ToolError::Cancelled)?
    .map_err(|err| match err {
        crate::RuntimeError::Tool(err) => err,
        err => ToolError::Failed(err.to_string()),
    })
}

pub(super) async fn run_scoped(
    p: Arc<RuntimeProfile>,
    call: &Call,
    args: serde_json::Value,
    turn: TurnId,
    ctx: ToolContext,
) -> ToolDone {
    let cancel = ctx.cancel.clone();
    let scope = ctx.scope.clone();
    let compact = ctx.compact.clone();
    let tracker = scope.as_ref().map(|s| s.tracker.clone());
    let run = std::panic::AssertUnwindSafe(tool(&p, call, args, turn, ctx)).catch_unwind();
    let out = match scope {
        Some(scope) => super::EFFECT.scope(scope, run).await,
        None => run.await,
    };
    let mut done = out.unwrap_or_else(|_| failed(ToolError::Cleanup("tool panicked".into())));
    let stopped = cancel.is_cancelled();
    cancel.cancel();
    if let Some(tracker) = tracker {
        tracker.join().await;
    }
    let post = PostToolCall {
        turn,
        occ: call.occ,
        tool: call.tool.clone(),
        status: done.status,
        bytes: done.out.bytes(),
    };
    if !stopped && done.status == ToolStatus::Ok {
        done.compact =
            compact.and_then(|slot| slot.lock().unwrap_or_else(|err| err.into_inner()).take());
    }
    if !stopped {
        let out = tokio::time::timeout(Duration::from_secs(2), p.hooks.post_tool(&post)).await;
        let err = match out {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err.to_string()),
            Err(_) => Some("post-tool hook timed out".into()),
        };
        if let Some(err) = err {
            let msg = done.cleanup.get_or_insert_with(String::new);
            if !msg.is_empty() {
                msg.push_str(", ");
            }
            msg.push_str(&err);
        }
    }
    done
}

async fn tool(
    p: &RuntimeProfile,
    call: &Call,
    args: serde_json::Value,
    turn: TurnId,
    ctx: ToolContext,
) -> ToolDone {
    let budget = ctx.byte_budget;
    let prepare = async {
        let tool = p
            .tools
            .get(&call.tool)
            .ok_or_else(|| ToolError::InvalidArgs("unknown tool".into()))?;
        if ctx.policy != p.policy || !tool.supports_policy(&p.policy) {
            return Err(ToolError::Denied(format!(
                "tool {} does not support the execution policy",
                call.tool
            )));
        }
        let args = if call.admission == Admission::Approved {
            args
        } else {
            let check = PreToolCall::new(
                turn,
                call.occ.idx,
                call.call_id.clone(),
                None,
                call.tool.clone(),
                args,
            );
            let mode = if call.admission == Admission::Operator {
                ToolArgs::Operator
            } else {
                ToolArgs::Replay
            };
            authorize(p, check, &ctx.cancel, mode).await?
        };
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        Ok((tool, args))
    };

    let mut done = match prepare.await {
        Err(err) => call.not_started(err),
        Ok((tool, args)) => match tool.execute(args, ctx).await {
            Ok(out) => ToolDone {
                status: if out.is_error {
                    ToolStatus::Error
                } else {
                    ToolStatus::Ok
                },
                out,
                cleanup: None,
                compact: None,
            },
            Err(err) => failed(err),
        },
    };
    let limit = crate::capture_limit();
    if let Some(raw) = &mut done.out.raw
        && raw.len() > limit
    {
        raw.truncate(limit);
        raw.shrink_to_fit();
        done.out.raw_truncated = true;
    }
    done.admit_images(TOOL_IMAGE_BYTES);
    bound(&mut done.out, budget);
    done
}

fn failed(err: ToolError) -> ToolDone {
    let status = if matches!(
        err,
        ToolError::Cancelled | ToolError::Cleanup(_) | ToolError::Unknown(_)
    ) {
        ToolStatus::Unknown
    } else {
        ToolStatus::Error
    };
    ToolDone {
        status,
        out: ToolOutput {
            model_view: err.to_string(),
            is_error: true,
            ..ToolOutput::default()
        },
        cleanup: matches!(err, ToolError::Cleanup(_)).then(|| err.to_string()),
        compact: None,
    }
}

pub(super) fn view_bytes(out: &ToolOutput) -> usize {
    out.model_view.len().saturating_add(image_bytes(out))
}

impl ToolDone {
    fn skipped() -> Self {
        Self {
            status: ToolStatus::Skipped,
            out: ToolOutput {
                model_view: "Tool skipped because the turn was stopped.".into(),
                ..ToolOutput::default()
            },
            cleanup: None,
            compact: None,
        }
    }

    pub(super) fn admit_images(&mut self, room: usize) -> usize {
        let n = image_bytes(&self.out);
        if n <= room {
            return n;
        }
        self.out.images.clear();
        self.out.truncated = true;
        self.out.model_view =
            "Tool attachments omitted: image budget exceeded. Retry with smaller images.".into();
        self.out.is_error = true;
        if self.status == ToolStatus::Ok {
            self.status = ToolStatus::Error;
        }
        0
    }
}

pub(super) fn image_bytes(out: &ToolOutput) -> usize {
    out.images.iter().fold(0_usize, |n, img| {
        n.saturating_add(img.media_type.len())
            .saturating_add(img.data_b64.len())
    })
}

pub(super) fn bound(out: &mut ToolOutput, mut remaining: usize) {
    if out.is_error {
        // Diagnostics must survive even when successful tool views have exhausted the budget.
        remaining = remaining.max(DIAGNOSTIC_BYTES);
        if out.model_view.trim().is_empty() {
            out.model_view = "Tool failed without a diagnostic.".into();
        }
    }
    if out.model_view.len() > remaining {
        out.model_view
            .truncate(out.model_view.floor_char_boundary(remaining));
        out.truncated = true;
    }
}

fn append(out: &mut String, text: &str) {
    let n = text.floor_char_boundary(CAP.saturating_sub(out.len()));
    out.push_str(&text[..n]);
}
