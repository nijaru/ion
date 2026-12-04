use std::{
    future::{Future, ready},
    pin::Pin,
    sync::Arc,
};

use ion_core::{OccurrenceId, ToolStatus, TurnId};
use ion_wire::Request;
use serde_json::Value;

use crate::{HookError, RuntimeError, ToolCatalog};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny(String),
    ModifyArgs(Value),
}

#[derive(Debug, Clone)]
pub struct PreToolCall {
    pub turn: TurnId,
    pub idx: u16,
    pub call_id: String,
    pub tool: String,
    pub args: Value,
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

pub trait Hook: Send + Sync {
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

#[derive(Clone, Default)]
pub struct HookPipeline(Arc<[Arc<dyn Hook>]>);

impl HookPipeline {
    pub fn new(hooks: Vec<Arc<dyn Hook>>) -> Self {
        Self(hooks.into())
    }

    pub async fn pre_model(&self, req: &Request) -> Result<(), HookError> {
        for hook in self.0.iter() {
            hook.pre_model(req).await?;
        }
        Ok(())
    }

    pub async fn pre_tool(
        &self,
        call: PreToolCall,
        tools: &ToolCatalog,
    ) -> Result<Value, RuntimeError> {
        self.check_tool(call, tools, false).await
    }

    pub(crate) async fn recheck_tool(
        &self,
        call: PreToolCall,
        tools: &ToolCatalog,
    ) -> Result<Value, RuntimeError> {
        self.check_tool(call, tools, true).await
    }

    async fn check_tool(
        &self,
        mut call: PreToolCall,
        tools: &ToolCatalog,
        recovered: bool,
    ) -> Result<Value, RuntimeError> {
        tools.validate(&call.tool, &call.args)?;
        let mut original = None;
        for hook in self.0.iter() {
            match hook.pre_tool(&call).await? {
                HookDecision::Allow => {}
                HookDecision::Deny(reason) => return Err(HookError(reason).into()),
                HookDecision::ModifyArgs(args) => {
                    tools.validate(&call.tool, &args)?;
                    let old = std::mem::replace(&mut call.args, args);
                    if recovered && original.is_none() {
                        original = Some(old);
                    }
                }
            }
        }
        if original.is_some_and(|args| args != call.args) {
            return Err(crate::ToolError::InvalidArgs(
                "hook changed arguments of a recovered intent".into(),
            )
            .into());
        }
        Ok(call.args)
    }

    pub async fn post_tool(&self, call: &PostToolCall) -> Result<(), HookError> {
        let mut err = Ok(());
        for hook in self.0.iter() {
            err = err.and(hook.post_tool(call).await);
        }
        err
    }

    pub async fn on_stop(&self, turn: TurnId) -> Result<(), HookError> {
        let mut err = Ok(());
        for hook in self.0.iter() {
            err = err.and(hook.on_stop(turn).await);
        }
        err
    }
}
