use ion_core::ReplayPolicy;
use ion_runtime::{Tool, ToolContext, ToolError, ToolFuture, ToolOutput, capture_limit};
use ion_wire::ToolSpec;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    CodeError, CodeLimits, CodeOutcome, CodeRuntime, CodeStep, HostRequest, MontyRuntime,
    check_cancel,
};
use crate::{CAP, args, spec};

pub(super) const NAME: &str = "code_exec";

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
                    .map(|out| tool_result(&name, out))
                    .map_err(CodeError::from),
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
            Some(catalog) => list(catalog.specs(), query, cap),
            None => Value::Array(Vec::new()),
        }
    }

    fn describe_tool(&self, ctx: &ToolContext, name: &str) -> Result<Value, CodeError> {
        let spec = ctx
            .active_tools()
            .and_then(|catalog| catalog.spec(name))
            .filter(|spec| spec.name != NAME && spec.name != "compact")
            .ok_or_else(|| CodeError::HostCall("tool is not in the active catalog".into()))?;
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

fn matches(text: &str, query: &str) -> bool {
    query.is_empty()
        || text
            .as_bytes()
            .windows(query.len())
            .any(|part| part.eq_ignore_ascii_case(query.as_bytes()))
}

fn list<'a>(tools: impl Iterator<Item = &'a ToolSpec>, query: Option<&str>, cap: usize) -> Value {
    let mut out = Vec::new();
    let mut room = cap.saturating_sub(2);
    for spec in tools
        .filter(|spec| {
            spec.name != NAME
                && spec.name != "compact"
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
    fn spec(&self) -> ToolSpec {
        spec(
            NAME,
            "Run bounded Python in a sandbox and combine tool results in one script.",
            json!({
                "code": {"type": "string", "description": "Python script. Use list_tools(query=None) for up to 128 matching active tools, api(name) for the exact argument schema, call_tool(name, args=None) returning {ok, output, omitted_images, truncated}, print(...), and a final expression for the return value."},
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

fn tool_result(name: &str, out: ToolOutput) -> Value {
    let text = &out.model_view;
    let truncated = out.truncated
        || out.raw_truncated
        || match name {
            "read" => text.lines().next().is_some_and(|line| {
                line.contains("next_line=") || line.contains("next_byte_offset=")
            }),
            "subagent" | "toolbox" => serde_json::from_str::<Value>(text)
                .is_ok_and(|v| v["truncated"] == true || v["outcome"] == "max_tokens"),
            "bash" => text
                .lines()
                .any(|line| matches!(line, "[Truncated]" | "[Partial output]")),
            _ => text.lines().last().is_some_and(|line| {
                line.starts_with("[Search incomplete")
                    || line.starts_with("[Results truncated")
                    || matches!(
                        line,
                        "[MCP output truncated]"
                            | "[bytes]"
                            | "[matches]"
                            | "[results]"
                            | "[Incomplete]"
                    )
            }),
        };
    json!({"ok": !out.is_error, "output": out.model_view, "omitted_images": out.images.len(), "truncated": truncated})
}

#[test]
fn nested_result_discloses_missing_media_and_partial_text() {
    let out = ToolOutput {
        images: vec![ion_wire::ImageData {
            media_type: "image/png".into(),
            data_b64: "YWJj".into(),
        }],
        raw_truncated: true,
        ..Default::default()
    };
    let result = tool_result("probe", out);
    assert_eq!(result["omitted_images"], 1);
    assert_eq!(result["truncated"], true);
    let page = tool_result("read", crate::text("sha256=abc next_line=2\nhello".into()));
    assert_eq!(page["truncated"], true);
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
