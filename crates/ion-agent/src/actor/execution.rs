use crate::{
    PostToolCall, PreToolCall, RuntimeProfile, TOOL_IMAGE_BYTES, ToolContext, ToolError,
    ToolOutcome, ToolOutput, hook::ToolArgs,
};
use futures_util::FutureExt;
use ion_session::{ToolStatus, TurnId};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
pub(super) struct Call {
    pub generation: u64,
    pub occ: ion_session::OccurrenceId,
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
    pub compact: Option<ion_session::CompactRequest>,
}

pub(super) async fn authorize(
    p: &RuntimeProfile,
    mut call: PreToolCall,
    cancel: &CancellationToken,
    mode: ToolArgs,
) -> Result<serde_json::Value, ToolError> {
    if let Some(tool) = p.tools.get(&call.tool) {
        if !tool.supports_policy(&p.policy) {
            return Err(ToolError::Denied(format!(
                "tool {} does not support the execution policy",
                call.tool
            )));
        }
        if mode == ToolArgs::Fresh {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tool.prepare_args(&mut call.args);
            }))
            .map_err(|_| ToolError::Failed("tool argument preparation panicked".into()))?;
        }
    }
    tokio::select! {
    biased;
    () = cancel.cancelled() => Err(ToolError::Cancelled),
    out = p.hooks.check_tool(call, &p.tools, p.approval.as_deref(), mode) => out.map_err(|err| match err {
            crate::RuntimeError::Tool(err) => err,
            err => ToolError::Failed(err.to_string()),
        })
    }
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
                status: match out.outcome {
                    ToolOutcome::Success => ToolStatus::Ok,
                    ToolOutcome::Failure => ToolStatus::Error,
                    ToolOutcome::Interrupted => ToolStatus::Interrupted,
                },
                out,
                cleanup: None,
                compact: None,
            },
            Err(err) => failed(err),
        },
    };
    done.out.bound_raw(crate::capture_limit());
    done.admit_images(TOOL_IMAGE_BYTES);
    done.out.bound_text(budget);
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
            outcome: ToolOutcome::Failure,
            ..ToolOutput::default()
        },
        cleanup: matches!(err, ToolError::Cleanup(_)).then(|| err.to_string()),
        compact: None,
    }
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
        let n = self.out.image_bytes();
        if n <= room {
            return n;
        }
        self.out.omit_images();
        if self.status == ToolStatus::Ok {
            self.status = ToolStatus::Error;
        }
        0
    }
}
