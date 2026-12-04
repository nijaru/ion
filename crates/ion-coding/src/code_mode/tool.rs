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
    /// Execution requires a tracking allocator by default. Embedders can install
    /// `monty_alloc::LimitedAllocator` globally or use [CodeLimits::allow_untracked_memory].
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
                HostRequest::ListTools => Ok(self.list_tools(ctx)),
            };
            step = MontyRuntime.resume(state, result, ctx).await?;
        }
    }

    fn list_tools(&self, ctx: &ToolContext) -> Value {
        let cap = self.limits.max_result_bytes;
        match ctx.catalog() {
            Some(catalog) => list(
                catalog
                    .iter_specs()
                    .map(|spec| (spec.name.as_str(), spec.description.as_str())),
                cap,
            ),
            None => list(
                self.tools
                    .iter()
                    .map(|(name, desc)| (name.as_str(), desc.as_str())),
                cap,
            ),
        }
    }
}

fn list<'a>(tools: impl Iterator<Item = (&'a str, &'a str)>, cap: usize) -> Value {
    let mut out = Vec::new();
    let mut room = cap.saturating_sub(2);
    for (name, desc) in tools.filter(|(name, _)| *name != NAME).take(128) {
        if name.len() > room {
            continue;
        }
        let end = desc.char_indices().nth(256).map_or(desc.len(), |(i, _)| i);
        let item = json!({"name": name, "description": &desc[..end]});
        let n = item.to_string().len() + usize::from(!out.is_empty());
        if n > room {
            break;
        }
        room -= n;
        out.push(item);
    }
    Value::Array(out)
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
        let CodeLimits {
            max_duration,
            max_recursion_depth,
            max_suspensions,
            max_print_bytes,
            max_result_bytes,
            max_code_bytes,
            require_memory_tracker,
        } = self.limits;
        // Saved CLI turns use this identity in their recovery proof.
        let policy = if require_memory_tracker {
            ""
        } else {
            ":allow_untracked_memory"
        };
        format!(
            "{}:v1:CodeLimits {{ max_duration: {max_duration:?}, max_recursion_depth: {max_recursion_depth}, \
             max_suspensions: {max_suspensions}, max_print_bytes: {max_print_bytes}, max_result_bytes: {max_result_bytes}, \
             max_code_bytes: {max_code_bytes} }}:{:?}{policy}",
            std::any::type_name::<Self>(),
            self.tools
        )
    }

    fn execute(&self, val: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let out = self.run(args(val)?, &ctx).await.map_err(|err| match err {
                CodeError::Cancelled => ToolError::Cancelled,
                CodeError::Unknown(err) => ToolError::Unknown(err),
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
