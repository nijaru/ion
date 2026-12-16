use std::{
    future::{Future, ready},
    pin::Pin,
    sync::Arc,
};

use futures_util::FutureExt;
use ion_ai::Request;
use ion_session::{OccurrenceId, ToolStatus, TurnId};
use serde_json::Value;

use crate::{HookError, RuntimeError, ToolCatalog, ToolError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny(String),
    RequireApproval { reason: String },
}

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
    pub(crate) fn new(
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

#[derive(Debug, Clone)]
pub struct PostToolCall {
    pub turn: TurnId,
    pub occ: OccurrenceId,
    pub tool: String,
    pub status: ToolStatus,
    pub bytes: usize,
}

pub type HookFuture<'a, T = ()> = Pin<Box<dyn Future<Output = Result<T, HookError>> + Send + 'a>>;

pub trait Approval: Send + Sync {
    fn approve<'a>(&'a self, call: &'a PreToolCall, reason: &'a str) -> HookFuture<'a, bool>;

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
        tools: &ToolCatalog,
        approval: Option<&dyn Approval>,
        mode: ToolArgs,
    ) -> Result<Value, RuntimeError> {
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
        for hook in self.0.iter() {
            match invoke("pre-tool hook", || hook.pre_tool(&call)).await? {
                HookDecision::Allow => {}
                HookDecision::Deny(reason) => return Err(ToolError::Denied(reason).into()),
                HookDecision::RequireApproval { reason } => {
                    if let Some(approval) = approval
                        && invoke("approval", || approval.approve(&call, &reason)).await?
                    {
                        continue;
                    }
                    return Err(ToolError::Denied(reason).into());
                }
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
