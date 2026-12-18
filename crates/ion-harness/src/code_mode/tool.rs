use ion_agent::{Tool, ToolCatalog, ToolContext, ToolError, ToolFuture, ToolOutput, capture_limit};
use ion_ai::ToolSpec;
use ion_session::ReplayPolicy;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    CodeError, CodeLimits, CodeOutcome, CodeRuntime, CodeStep, HostRequest, MontyRuntime,
    check_cancel,
};
use crate::{CAP, args, spec};

pub(super) const NAME: &str = "codemode";

#[derive(Debug, Clone, Default)]
pub struct CodeExecTool {
    limits: CodeLimits,
}

impl CodeExecTool {
    /// Execution requires a tracking allocator by default. Embedders can install
    /// `monty_alloc::LimitedAllocator` globally or use [CodeLimits::allow_untracked_memory].
    pub fn new(limits: CodeLimits) -> Self {
        Self { limits }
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
                    .invoke_tool(&name, args)
                    .await
                    .map(tool_result)
                    .map_err(|err| match err {
                        ToolError::InvalidArgs(_)
                            if ctx
                                .active_tools()
                                .is_some_and(|tools| tools.spec(&name).is_none()) =>
                        {
                            unavailable()
                        }
                        _ => err.into(),
                    }),
                HostRequest::ListTools { query } => Ok(self.list_tools(ctx, query.as_deref())),
                HostRequest::DescribeTool { name } => self.describe_tool(ctx, &name),
            };
            step = MontyRuntime.resume(state, result, ctx).await?;
        }
    }

    fn list_tools(&self, ctx: &ToolContext, query: Option<&str>) -> Value {
        let active = ctx.active_tools();
        let cap = self.limits.max_result_bytes;
        match active {
            Some(catalog) => list(catalog, query, cap),
            None => Value::Array(Vec::new()),
        }
    }

    fn describe_tool(&self, ctx: &ToolContext, name: &str) -> Result<Value, CodeError> {
        let spec = ctx
            .active_tools()
            .filter(|catalog| callable(catalog, name))
            .and_then(|catalog| catalog.spec(name))
            .ok_or_else(unavailable)?;
        let out = json!({
            "name": spec.name,
            "description": spec.description,
            "schema": spec.schema,
        });
        if out.to_string().len() > self.limits.max_result_bytes {
            return Err(CodeError::HostCall(
                "tool schema exceeds the host result limit".into(),
            ));
        }
        Ok(out)
    }
}

fn unavailable() -> CodeError {
    CodeError::HostCall("Unknown tool. Run print(list_tools()) directly in Python, without imports. Pass only a listed name to call_tool(name, args).".into())
}

fn matches(text: &str, query: &str) -> bool {
    query.is_empty()
        || text
            .as_bytes()
            .windows(query.len())
            .any(|part| part.eq_ignore_ascii_case(query.as_bytes()))
}

fn callable(tools: &ToolCatalog, name: &str) -> bool {
    name != NAME && !tools.direct_only(name)
}

fn list(tools: &ToolCatalog, query: Option<&str>, cap: usize) -> Value {
    let mut out = Vec::new();
    let mut room = cap.saturating_sub(2);
    for spec in tools
        .specs()
        .filter(|spec| {
            callable(tools, &spec.name)
                && query.is_none_or(|q| matches(&spec.name, q) || matches(&spec.description, q))
        })
        .take(128)
    {
        let name = &spec.name;
        let desc = &spec.description;
        if name.len() > room {
            continue;
        }
        let end = desc.char_indices().nth(256).map_or(desc.len(), |(i, _)| i);
        let item = json!({"name": name, "description": &desc[..end]});
        let n = item.to_string().len() + usize::from(!out.is_empty());
        if n > room {
            continue;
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
    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        spec(
            NAME,
            "Call active tools from bounded Python and combine their results. Use call_tool(name, args) for workspace access; direct filesystem and process APIs are disabled.",
            json!({
                "code": {"type": "string", "description": "Python script, no code fences. Built-ins (no imports): print(list_tools()) shows callable tools (up to 128; optional query; excludes compact and codemode). api(name) gives the schema. call_tool(name, args) takes a dict and returns {ok, output, omitted_images, truncated}. Use print(...) or a final expression, not a top-level return."},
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
        let limits = json!([
            max_duration.as_secs(),
            max_duration.subsec_nanos(),
            max_recursion_depth,
            max_suspensions,
            max_print_bytes,
            max_result_bytes,
            max_code_bytes,
            require_memory_tracker
        ]);
        format!(
            "ion-coding:code_exec:v2:{:x}",
            Sha256::digest(limits.to_string())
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

fn tool_result(out: ToolOutput) -> Value {
    let truncated = out.truncated;
    json!({"ok": !out.is_error(), "output": out.model_view, "omitted_images": out.images.len(), "truncated": truncated})
}

#[test]
fn nested_result_discloses_missing_media_and_partial_text() {
    let out = ToolOutput {
        images: vec![ion_ai::ImageData {
            media_type: "image/png".into(),
            data_b64: "YWJj".into(),
        }],
        truncated: true,
        ..Default::default()
    };
    let result = tool_result(out);
    assert_eq!(result["omitted_images"], 1);
    assert_eq!(result["truncated"], true);
    let literal = tool_result(crate::text("[Truncated]\n[bytes]\n[results]".into()));
    assert_eq!(literal["truncated"], false);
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
        truncated: true,
        raw: Some(view.into_bytes()),
        raw_truncated,
        ..ToolOutput::default()
    }
}
