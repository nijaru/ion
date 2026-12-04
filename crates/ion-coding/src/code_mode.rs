//! Bounded scripts that yield to the coding tool host.

mod convert;
mod monty;
mod tool;

use std::{future::Future, time::Duration};

use ion_runtime::{ToolContext, ToolError};
use serde_json::Value;

pub use self::{monty::MontyRuntime, tool::CodeExecTool};

#[derive(Debug, Clone, Copy)]
pub struct CodeLimits {
    pub max_duration: Duration,
    pub max_recursion_depth: usize,
    pub max_suspensions: usize,
    pub max_print_bytes: usize,
    pub max_result_bytes: usize,
    pub max_code_bytes: usize,
}

impl Default for CodeLimits {
    fn default() -> Self {
        Self {
            max_duration: Duration::from_secs(5),
            max_recursion_depth: 64,
            max_suspensions: 32,
            max_print_bytes: 64 * 1024,
            max_result_bytes: 128 * 1024,
            max_code_bytes: 128 * 1024,
        }
    }
}

#[derive(Debug)]
pub struct CodeOutcome {
    pub value: Value,
    pub stdout: String,
    pub host_calls: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum CodeError {
    #[error("compile error: {0}")]
    Compile(String),
    #[error("{0}")]
    Runtime(String),
    #[error("code limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("{0}")]
    HostCall(String),
    #[error("{0}")]
    Unknown(String),
    #[error("script cancelled")]
    Cancelled,
    #[error("conversion error: {0}")]
    Conversion(String),
    #[error("tool cleanup failed: {0}")]
    Cleanup(String),
}

impl From<ToolError> for CodeError {
    fn from(err: ToolError) -> Self {
        match err {
            ToolError::Cancelled => Self::Cancelled,
            ToolError::Unknown(err) => Self::Unknown(err),
            ToolError::Cleanup(err) => Self::Cleanup(err),
            err => Self::HostCall(err.to_string()),
        }
    }
}

#[derive(Debug)]
pub enum HostRequest {
    CallTool { name: String, args: Value },
    ListTools,
}

pub enum CodeStep<S> {
    Yield { request: HostRequest, state: S },
    Complete(CodeOutcome),
}

pub trait CodeRuntime: Send + Sync {
    type State: Send;

    fn start(
        &self,
        code: String,
        input: Value,
        limits: CodeLimits,
        ctx: &ToolContext,
    ) -> impl Future<Output = Result<CodeStep<Self::State>, CodeError>> + Send;

    fn resume(
        &self,
        state: Self::State,
        result: Result<Value, CodeError>,
        ctx: &ToolContext,
    ) -> impl Future<Output = Result<CodeStep<Self::State>, CodeError>> + Send;
}

fn check_cancel(ctx: &ToolContext) -> Result<(), CodeError> {
    if ctx.cancel.is_cancelled() {
        return Err(CodeError::Cancelled);
    }
    Ok(())
}
