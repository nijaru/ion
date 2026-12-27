use std::{
    future::{Future, ready},
    pin::Pin,
    sync::Arc,
};

use futures_util::FutureExt;
use ion_ai::Request;
use ion_session::{OccurrenceId, ToolStatus, TurnId};
use serde_json::Value;

use crate::{HookError, RuntimeError, ToolError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny(String),
    RequireApproval { reason: String },
}

use crate::PreToolCall;

#[derive(Debug, Clone)]
pub struct PostToolCall {
    pub turn: TurnId,
    pub occ: OccurrenceId,
    pub tool: String,
    pub status: ToolStatus,
    pub bytes: usize,
}

pub type HookFuture<'a, T = ()> = Pin<Box<dyn Future<Output = Result<T, HookError>> + Send + 'a>>;

/// A single normalized action in its actual execution environment.
pub struct ApprovalRequest<'a> {
    pub call: &'a PreToolCall,
    pub reason: &'a str,
    pub session: &'a ion_session::SessionId,
    pub cwd: &'a std::path::Path,
    pub cancel: &'a crate::CancellationToken,
}

pub trait Approval: Send + Sync {
    fn approve<'a>(&'a self, request: ApprovalRequest<'a>) -> HookFuture<'a, bool>;

    fn execution_identity(&self) -> &str {
        std::any::type_name::<Self>()
    }
}

pub trait Hook: Send + Sync {
    fn execution_identity(&self) -> &str {
        std::any::type_name::<Self>()
    }

    fn normalize_tool<'a>(&'a self, _call: &'a PreToolCall) -> HookFuture<'a, Option<Value>> {
        Box::pin(ready(Ok(None)))
    }

    fn pre_model<'a>(&'a self, _req: &'a Request) -> HookFuture<'a> {
        Box::pin(ready(Ok(())))
    }

    /// Evaluate policy without effects. Rechecked after waiting for approvals.
    fn pre_tool<'a>(&'a self, _call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(ready(Ok(HookDecision::Allow)))
    }

    fn post_tool<'a>(&'a self, _call: &'a PostToolCall) -> HookFuture<'a> {
        Box::pin(ready(Ok(())))
    }

    fn on_stop(&self, _turn: TurnId) -> HookFuture<'_> {
        Box::pin(ready(Ok(())))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolArgs {
    Fresh,
    Replay,
    Operator,
}

#[derive(Clone, Default)]
pub struct HookPipeline(Arc<[Arc<dyn Hook>]>);

// A callback can panic either while constructing its future or polling it.
// Keep that failure local to the same call as an ordinary hook error.
async fn invoke<'a, T>(stage: &str, f: impl FnOnce() -> HookFuture<'a, T>) -> Result<T, HookError> {
    std::panic::AssertUnwindSafe(async { f().await })
        .catch_unwind()
        .await
        .map_err(|_| HookError(format!("{stage} panicked")))?
}

impl HookPipeline {
    pub fn new(hooks: Vec<Arc<dyn Hook>>) -> Self {
        Self(hooks.into())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) async fn pre_model(&self, req: &Request) -> Result<(), HookError> {
        for hook in self.0.iter() {
            invoke("pre-model hook", || hook.pre_model(req)).await?;
        }
        Ok(())
    }

    pub(crate) fn identities(&self) -> Vec<&str> {
        self.0
            .iter()
            .map(|hook| hook.execution_identity())
            .collect()
    }

    pub(crate) async fn check_tool(
        &self,
        mut call: PreToolCall,
        profile: &crate::RuntimeProfile,
        session: &ion_session::SessionId,
        cancel: &crate::CancellationToken,
        mode: ToolArgs,
    ) -> Result<Value, RuntimeError> {
        let tools = &profile.tools;
        tools.validate(&call.tool, &call.args)?;
        if mode != ToolArgs::Replay {
            for hook in self.0.iter() {
                if let Some(args) =
                    invoke("tool normalization hook", || hook.normalize_tool(&call)).await?
                {
                    if mode == ToolArgs::Operator && args != call.args {
                        return Err(ToolError::Denied(
                            "Hook would change the recorded operator arguments".into(),
                        )
                        .into());
                    }
                    tools.validate(&call.tool, &args)?;
                    call.args = args;
                }
            }
        }
        let mut reviews = Vec::new();
        for (index, hook) in self.0.iter().enumerate() {
            match invoke("pre-tool hook", || hook.pre_tool(&call)).await? {
                HookDecision::Allow => {}
                HookDecision::Deny(reason) => return Err(ToolError::Denied(reason).into()),
                HookDecision::RequireApproval { reason } => reviews.push((index, reason)),
            }
        }
        for (_, reason) in &reviews {
            let request = ApprovalRequest {
                call: &call,
                reason,
                session,
                cwd: profile.cwd(),
                cancel,
            };
            if let Some(approval) = &profile.approval
                && invoke("approval", || approval.approve(request)).await?
            {
                continue;
            }
            return Err(ToolError::Denied(reason.clone()).into());
        }
        if !reviews.is_empty() {
            // The action and profile are frozen, but a hook's authority can
            // change while another reviewer is deciding. Never transfer a grant.
            for (index, hook) in self.0.iter().enumerate() {
                match invoke("pre-tool hook", || hook.pre_tool(&call)).await? {
                    HookDecision::Allow => {}
                    HookDecision::RequireApproval { reason }
                        if reviews.iter().any(|(i, r)| *i == index && *r == reason) => {}
                    HookDecision::Deny(reason) | HookDecision::RequireApproval { reason } => {
                        return Err(ToolError::Denied(reason).into());
                    }
                }
            }
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled.into());
            }
        }
        Ok(call.args)
    }

    pub(crate) async fn post_tool(&self, call: &PostToolCall) -> Result<(), HookError> {
        let mut err = Ok(());
        for hook in self.0.iter() {
            err = err.and(invoke("post-tool hook", || hook.post_tool(call)).await);
        }
        err
    }

    pub(crate) async fn on_stop(&self, turn: TurnId) -> Result<(), HookError> {
        let mut err = Ok(());
        for hook in self.0.iter() {
            err = err.and(invoke("stop hook", || hook.on_stop(turn)).await);
        }
        err
    }
}
