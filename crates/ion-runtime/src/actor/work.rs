use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};

use futures_util::StreamExt;
use ion_core::{LiveTail, RejectedCall, ToolStatus, TurnId};
use ion_wire::{ContentPart, Request, Response, StopReason, StreamEvent, WireError};
use tokio::{
    sync::broadcast,
    time::{Instant, sleep_until},
};
use tokio_util::sync::CancellationToken;

use crate::{Notice, PreToolCall, RuntimeProfile, ToolContext, ToolError, ToolOutput};

pub(super) const CAP: usize = 50 * 1024;

pub(super) struct Model {
    pub response: Response,
    pub rejected: Vec<RejectedCall>,
}

pub(super) struct Call {
    pub generation: u64,
    pub occ: ion_core::OccurrenceId,
    pub call_id: String,
    pub tool: String,
}

pub(super) struct ToolDone {
    pub status: ToolStatus,
    pub out: ToolOutput,
    pub cleanup: Option<String>,
}

pub(super) async fn model(
    p: &RuntimeProfile,
    req: Request,
    notices: &broadcast::Sender<Notice>,
    cancel: &CancellationToken,
) -> Result<Response, WireError> {
    let run = async {
        p.hooks
            .pre_model(&req)
            .await
            .map_err(|err| WireError::InvalidRequest(err.to_string()))?;
        let mut events = p.provider.stream(req).await?;
        let mut live = LiveTail::default();
        let mut tools = HashSet::new();
        let mut at = Instant::now();
        let mut dirty = false;
        loop {
            let ev = tokio::select! {
                biased;
                () = sleep_until(at), if dirty => {
                    if notices.receiver_count() != 0 {
                        let _ = notices.send(Notice::Live(live.clone()));
                    }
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
                        live.active_tools.push(name);
                    }
                }
                StreamEvent::ToolCallDelta { .. } => continue,
                StreamEvent::Done(resp) => return Ok(resp),
            }
            dirty = true;
        }
        Err(WireError::TruncatedStream(
            "model stream ended without Done".into(),
        ))
    };
    cancelled(cancel, run).await?
}

pub(super) async fn prepare(
    mut resp: Response,
    p: &RuntimeProfile,
    turn: TurnId,
    cancel: &CancellationToken,
) -> Result<Model, WireError> {
    let mut rejected = Vec::new();
    if matches!(resp.stop, StopReason::EndTurn | StopReason::ToolUse) {
        let calls = resp.parts.iter_mut().filter_map(|part| match part {
            ContentPart::ToolCall { id, name, args } => Some((id, name, args)),
            _ => None,
        });
        for (i, (id, name, args)) in calls.enumerate() {
            let idx =
                u16::try_from(i).map_err(|_| WireError::Protocol("tool batch too large".into()))?;
            let call = PreToolCall {
                turn,
                idx,
                call_id: id.clone(),
                tool: name.clone(),
                args: args.clone(),
            };
            match cancelled(cancel, p.hooks.pre_tool(call, &p.tools)).await? {
                Ok(out) => *args = out,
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

pub(super) async fn tool(
    p: Arc<RuntimeProfile>,
    call: &Call,
    args: serde_json::Value,
    turn: TurnId,
    ctx: ToolContext,
    approved: bool,
) -> ToolDone {
    let budget = ctx.byte_budget;
    let run = async {
        let tool = p
            .tools
            .get(&call.tool)
            .ok_or_else(|| ToolError::InvalidArgs("unknown tool".into()))?;
        let args = if approved {
            args
        } else {
            let check = PreToolCall {
                turn,
                idx: call.occ.idx,
                call_id: call.call_id.clone(),
                tool: call.tool.clone(),
                args,
            };
            cancelled(&ctx.cancel, p.hooks.recheck_tool(check, &p.tools))
                .await
                .map_err(|_| ToolError::Cancelled)?
                .map_err(|err| ToolError::InvalidArgs(err.to_string()))?
        };
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        tool.execute(args, ctx).await
    };

    let (status, mut out, cleanup) = match run.await {
        Ok(out) => (
            if out.is_error {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            },
            out,
            None,
        ),
        Err(err) => {
            let status = if matches!(err, ToolError::Cancelled | ToolError::Cleanup(_)) {
                ToolStatus::Unknown
            } else {
                ToolStatus::Error
            };
            let cleanup = matches!(err, ToolError::Cleanup(_)).then(|| err.to_string());
            (
                status,
                ToolOutput {
                    model_view: err.to_string(),
                    is_error: true,
                    ..ToolOutput::default()
                },
                cleanup,
            )
        }
    };
    let mut remaining = budget;
    out.images.retain(|img| {
        let n = img.media_type.len().saturating_add(img.data_b64.len());
        if n > remaining {
            return false;
        }
        remaining -= n;
        true
    });
    out.model_view
        .truncate(out.model_view.floor_char_boundary(remaining));
    ToolDone {
        status,
        out,
        cleanup,
    }
}

fn append(out: &mut String, text: &str) {
    let n = text.floor_char_boundary(CAP.saturating_sub(out.len()));
    out.push_str(&text[..n]);
}
