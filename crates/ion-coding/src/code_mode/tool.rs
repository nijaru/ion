use ion_core::ReplayPolicy;
use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, capture_limit};
use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    CodeError, CodeLimits, CodeOutcome, CodeRuntime, CodeStep, HostRequest, MontyRuntime,
    check_cancel,
};
use crate::{CAP, args, spec};

pub(super) const NAME: &str = "code_exec";

#[derive(Debug, Clone, Default)]
pub struct CodeExecTool {
    limits: CodeLimits,
    tools: Vec<(String, String)>,
}

impl CodeExecTool {
    pub fn new(limits: CodeLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Supplies the tool descriptions advertised to scripts in this registration.
    pub fn with_tools(mut self, specs: impl IntoIterator<Item = ToolSpec>) -> Self {
        self.tools = specs
            .into_iter()
            .filter(|spec| spec.name != NAME)
            .map(|spec| (spec.name, spec.description))
            .collect();
        self
    }

    async fn run(&self, a: Args, ctx: &ToolContext) -> Result<CodeOutcome, CodeError> {
        let mut step = MontyRuntime
            .start(a.code, Value::Object(a.input), self.limits, ctx)
            .await?;
        loop {
            check_cancel(ctx)?;
            let (request, state) = match step {
                CodeStep::Complete(outcome) => return Ok(outcome),
                CodeStep::Yield { request, state } => (request, state),
            };
            let result = match request {
                HostRequest::CallTool { name, args } => ctx
                    .invoke_tool(name, args)
                    .await
                    .map(|out| json!({"ok": !out.is_error, "output": out.model_view}))
                    .map_err(CodeError::from),
                HostRequest::ListTools => Ok(Value::Array(
                    self.tools
                        .iter()
                        .map(|(name, description)| json!({ "name": name, "description": description }))
                        .collect(),
                )),
            };
            step = MontyRuntime.resume(state, result, ctx).await?;
        }
    }
}

#[derive(Deserialize)]
struct Args {
    code: String,
    #[serde(default)]
    input: Map<String, Value>,
}

impl Tool for CodeExecTool {
    fn spec(&self) -> ToolSpec {
        spec(
            NAME,
            "Run bounded Python in a sandbox and combine tool results in one script.",
            json!({
                "code": {"type": "string", "description": "Python script. Use call_tool(name, args=None), list_tools(), print(...), and a final expression for the return value."},
                "input": {"type": "object", "description": "Values available to the script as INPUT."}
            }),
            &["code"],
        )
    }

    fn replay(&self) -> ReplayPolicy {
        ReplayPolicy::Unsafe
    }

    fn execution_identity(&self) -> String {
        format!(
            "{}:v1:{:?}:{:?}",
            std::any::type_name::<Self>(),
            self.limits,
            self.tools
        )
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let out = self.run(args(val)?, &ctx).await.map_err(|err| match err {
                CodeError::Cancelled => ToolError::Cancelled,
                CodeError::Cleanup(err) => ToolError::Cleanup(err),
                err => ToolError::Failed(err.to_string()),
            })?;
            Ok(render(out, ctx.byte_budget.min(CAP), capture_limit()))
        })
    }
}

fn render(out: CodeOutcome, cap: usize, raw_cap: usize) -> ToolOutput {
    let mut view = format!("host_calls={}\nresult={}", out.host_calls, out.value);
    if !out.stdout.is_empty() {
        view.push_str("\nstdout:\n");
        view.push_str(&out.stdout);
    }
    if view.len() <= cap {
        return crate::text(view);
    }
    let n = view.floor_char_boundary(cap);
    let model_view = view[..n].to_owned();
    let raw_truncated = view.len() > raw_cap;
    view.truncate(view.floor_char_boundary(raw_cap));
    ToolOutput {
        model_view,
        raw: Some(view.into_bytes()),
        raw_truncated,
        ..ToolOutput::default()
    }
}
