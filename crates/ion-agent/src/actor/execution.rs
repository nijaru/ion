pub(super) use crate::turn::{Admission, Call, CallInfo};
use crate::{
    PostToolCall, PreToolCall, RuntimeProfile, ToolContext, ToolError, ToolOrigin, ToolOutcome,
    ToolOutput,
};
use futures_util::FutureExt;
use ion_session::{ToolStatus, TurnId};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub(super) struct ToolDone {
    pub status: ToolStatus,
    pub out: ToolOutput,
    pub cleanup: Vec<String>,
    pub compact: Option<ion_session::CompactRequest>,
}

pub(super) async fn authorize(
    p: &RuntimeProfile,
    session: &ion_session::SessionId,
    mut call: PreToolCall,
    cancel: &CancellationToken,
) -> Result<serde_json::Value, ToolError> {
    if let Some(tool) = p.tools.get(&call.tool) {
        if !tool.supports_policy(&p.policy) {
            return Err(ToolError::Denied(format!(
                "tool {} does not support the execution policy",
                call.tool
            )));
        }
        if call.origin == ToolOrigin::Proposed {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tool.prepare_args(&mut call.args);
            }))
            .map_err(|_| ToolError::Failed("tool argument preparation panicked".into()))?;
        }
    }
    tokio::select! {
    biased;
    () = cancel.cancelled() => Err(ToolError::Cancelled),
    out = p.hooks.check_tool(call, p, session, cancel) => out.map_err(|err| match err {
            crate::RuntimeError::Tool(err) => err,
            err => ToolError::Failed(err.to_string()),
        })
    }
}

pub(super) async fn run_scoped(
    p: Arc<RuntimeProfile>,
    call: &CallInfo,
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
        let nested = tracker.join().await;
        // A parent may return a child's error with `?`. Keep the original
        // reports, including identical failures from different children.
        done.cleanup.retain(|err| !nested.contains(err));
        done.cleanup.extend(nested);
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
            done.cleanup.push(err);
        }
    }
    done
}

async fn tool(
    p: &RuntimeProfile,
    call: &CallInfo,
    args: serde_json::Value,
    turn: TurnId,
    ctx: ToolContext,
) -> ToolDone {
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
            let check = PreToolCall {
                origin: if call.admission == Admission::Operator {
                    ToolOrigin::Operator
                } else {
                    ToolOrigin::Replay
                },
                turn,
                idx: call.occ.idx,
                call_id: call.call_id.clone(),
                parent: None,
                tool: call.tool.clone(),
                args,
            };
            let scope = ctx
                .scope
                .as_ref()
                .ok_or_else(|| ToolError::Denied("Missing execution owner".into()))?;
            authorize(p, &scope.session, check, &ctx.cancel).await?
        };
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        Ok((tool, args))
    };

    let mut done = match prepare.await {
        Err(err) => ToolDone::not_started(call, err),
        Ok((tool, args)) => match tool.execute(args, ctx).await {
            Ok(out) => ToolDone {
                status: out.outcome.status(),
                out,
                cleanup: Vec::new(),
                compact: None,
            },
            Err(err) => failed(err),
        },
    };
    done.out.bound_raw(crate::capture_limit());
    done
}

fn failure_status(err: &ToolError) -> ToolStatus {
    if matches!(
        err,
        ToolError::Cancelled | ToolError::Cleanup(_) | ToolError::Unknown(_)
    ) {
        ToolStatus::Unknown
    } else {
        ToolStatus::Error
    }
}

fn cleanup(err: ToolError) -> Vec<String> {
    match err {
        ToolError::Cleanup(msg) => vec![msg],
        _ => Vec::new(),
    }
}

fn failed(err: ToolError) -> ToolDone {
    if let ToolError::Observed { source, evidence } = err {
        let mut done = failed(*source);
        done.out.evidence = evidence;
        return done;
    }
    ToolDone {
        status: failure_status(&err),
        out: ToolOutput {
            model_view: err.to_string(),
            outcome: ToolOutcome::Failure,
            ..ToolOutput::default()
        },
        cleanup: cleanup(err),
        compact: None,
    }
}

impl ToolDone {
    pub(super) fn not_started(call: &CallInfo, err: ToolError) -> Self {
        let failure =
            (!matches!(err, ToolError::Cancelled)).then(|| (failure_status(&err), err.to_string()));
        let observed = call.not_started(failure);
        Self {
            status: observed.status,
            out: ToolOutput {
                model_view: observed.model_view,
                outcome: ToolOutcome::Failure,
                ..ToolOutput::default()
            },
            cleanup: cleanup(err),
            compact: None,
        }
    }
}
