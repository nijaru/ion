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

    async fn run(&self, a: Args, ctx: &ToolContext) -> Result<ToolOutput, CodeError> {
        // Stage writes locally. Only the successful, committed observation
        // replaces the session snapshot, never a host call in mid-script.
        let mut staged: Option<ion_session::Scratchpad> = None;
        let mut step = MontyRuntime
            .start(a.code, Value::Object(a.input), self.limits, ctx)
            .await?;
        loop {
            check_cancel(ctx)?;
            let (request, state) = match step {
                CodeStep::Complete(outcome) => {
                    let mut out = render(outcome, ctx.byte_budget.min(CAP), capture_limit());
                    out.scratch = staged;
                    return Ok(out);
                }
                CodeStep::Yield { request, state } => (request, state),
            };
            let max_result_bytes = self.limits.max_result_bytes;
            let result = match request {
                HostRequest::CallTool { name, args } => ctx
                    .invoke_tool(&name, args)
                    .await
                    .map(|out| tool_result(out, max_result_bytes))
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
                HostRequest::Load { key } => {
                    let pad = staged
                        .as_ref()
                        .or(ctx.scratch.as_ref())
                        .ok_or_else(no_scratch)?;
                    Ok(pad.load(&key).cloned().unwrap_or(Value::Null))
                }
                HostRequest::Store { key, value } => {
                    let pad = staged
                        .take()
                        .or_else(|| ctx.scratch.clone())
                        .ok_or_else(no_scratch)?;
                    staged = Some(
                        pad.store(key, value)
                            .map_err(|s| CodeError::LimitExceeded(s.into()))?,
                    );
                    Ok(Value::Null)
                }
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

fn no_scratch() -> CodeError {
    CodeError::HostCall("store and load require a direct session codemode call".into())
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
    for spec in tools.specs().filter(|spec| {
        callable(tools, &spec.name)
            && query.is_none_or(|q| matches(&spec.name, q) || matches(&spec.description, q))
    }) {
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
            "Combine tool results in sandboxed Python. Use call_tool for workspace access, not open() or subprocess. A script error does not undo earlier calls.",
            json!({
                "code": {"type": "string", "description": "Python script, no code fences. Built-ins (no imports): print(list_tools()) shows callable tools (optional query; bounded by host result bytes; excludes compact and codemode). api(name) gives the schema. call_tool(name, args) takes a dict and returns {ok, output, omitted_images, truncated, command_id}. A non-null command_id means the job still needs collection, even if ok. store(key, value) saves small JSON values for later direct codemode calls in this session only on script success. load(key) returns None if missing. Store None to delete. Use print(...) or a final expression, not a top-level return."},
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
            self.run(args(val)?, &ctx).await.map_err(|err| match err {
                CodeError::Cancelled => ToolError::Cancelled,
                CodeError::Unknown(err) => ToolError::Unknown(err),
                CodeError::Cleanup(err) => ToolError::Cleanup(err),
                err => ToolError::Failed(err.to_string()),
            })
        })
    }
}

fn tool_result(out: ToolOutput, max_bytes: usize) -> Value {
    let ok = !out.is_error();
    // A successful poll is not a successful exit. Preserve the handle even
    // when the output budget cuts off the text receipt.
    let command_id = match out.outcome {
        ion_agent::ToolOutcome::Yielded(id) | ion_agent::ToolOutcome::StopRequested(id) => {
            Some(id.to_string())
        }
        _ => None,
    };
    let omitted_images = out.images.len();
    let mut truncated = out.truncated;
    let mut output = out.model_view;
    let make = |output: &str, truncated: bool| json!({"ok": ok, "command_id":command_id, "output": output, "omitted_images": omitted_images, "truncated": truncated});
    let val = make(&output, truncated);
    if ion_ai::json_len(&val).is_ok_and(|n| n <= max_bytes) {
        return val;
    }
    // JSON escaping (e.g. control chars expanding 6x) can push an otherwise
    // within-budget tool output over the VM's serialized result limit.
    // `true` is one byte shorter than `false`. Don't claim a complete
    // result was clipped just to fit that last byte.
    let mut hi = if truncated {
        output.len()
    } else {
        output.floor_char_boundary(output.len().saturating_sub(1))
    };
    truncated = true;
    let overhead = ion_ai::json_len(&make("", true)).unwrap_or(64);
    let budget = max_bytes.saturating_sub(overhead);
    let mut lo = 0usize;
    while lo < hi {
        // Round up so the next scalar is tested even when it spans the midpoint.
        let mid = output.ceil_char_boundary(lo + (hi - lo).div_ceil(2));
        let encoded = ion_ai::json_len(&output[..mid]).map_or(usize::MAX, |n| n - 2);
        if encoded <= budget {
            lo = mid;
        } else {
            hi = output.floor_char_boundary(mid.saturating_sub(1));
        }
    }
    output.truncate(lo);
    make(&output, truncated)
}

#[test]
fn nested_result_keeps_the_longest_utf8_prefix_that_fits_json() {
    let source = "🐈a\u{1}界🍵";
    let empty = tool_result(crate::text(source.into()), 0);
    let overhead = ion_ai::json_len(&empty).unwrap();
    let full = tool_result(crate::text(source.into()), usize::MAX);
    for cap in overhead..=ion_ai::json_len(&full).unwrap() {
        let result = tool_result(crate::text(source.into()), cap);
        assert!(ion_ai::json_len(&result).unwrap() <= cap);
        let expected = source
            .char_indices()
            .map(|(i, _)| &source[..i])
            .chain([source])
            .rfind(|prefix| {
                let mut candidate = full.clone();
                candidate["output"] = json!(prefix);
                candidate["truncated"] = json!(*prefix != source);
                ion_ai::json_len(&candidate).unwrap() <= cap
            })
            .unwrap();
        assert_eq!(result["output"], expected, "cap {cap}");
        assert_eq!(result["truncated"], expected != source);
    }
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
    let result = tool_result(out, 128 * 1024);
    assert_eq!(result["omitted_images"], 1);
    assert_eq!(result["truncated"], true);
    let literal = tool_result(
        crate::text("[Truncated]\n[bytes]\n[results]".into()),
        128 * 1024,
    );
    assert_eq!(literal["truncated"], false);

    // Control characters expand 6x in JSON; bound serialized result without aborting Python.
    let expanded = tool_result(crate::text("\u{0001}".repeat(24_000)), 128 * 1024);
    assert_eq!(expanded["truncated"], true);
    assert!(ion_ai::json_len(&expanded).unwrap() <= 128 * 1024);
}

fn render(out: CodeOutcome, cap: usize, raw_cap: usize) -> ToolOutput {
    const TRUNCATED: &str = "\n[output truncated]";
    let mut view = format!("host_calls={}\nresult={}", out.host_calls, out.value);
    if !out.stdout.is_empty() {
        view.push_str("\nstdout:\n");
        view.push_str(&out.stdout);
    }
    if view.len() <= cap {
        return crate::text(view);
    }
    let model_view = if cap > TRUNCATED.len() {
        let n = view.floor_char_boundary(cap - TRUNCATED.len());
        format!("{}{TRUNCATED}", &view[..n])
    } else {
        // Admission supplies the omission notice when even the suffix won't fit.
        String::new()
    };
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

#[test]
fn zero_budget_keeps_the_code_result_as_an_artifact() {
    let out = CodeOutcome {
        value: json!(42),
        stdout: "evidence".into(),
        host_calls: 1,
    };
    let rendered = render(out, 0, 1024);
    assert!(rendered.model_view.is_empty() && rendered.truncated);
    assert!(!rendered.raw_truncated);
    assert_eq!(
        rendered.raw.as_deref(),
        Some(&b"host_calls=1\nresult=42\nstdout:\nevidence"[..])
    );
}

#[test]
fn render_discloses_truncation_within_the_model_budget() {
    let out = CodeOutcome {
        value: Value::Null,
        stdout: "x".repeat(200),
        host_calls: 1,
    };
    let rendered = render(out, 80, 1024);
    assert!(rendered.truncated);
    assert!(rendered.model_view.len() <= 80);
    assert!(rendered.model_view.ends_with("\n[output truncated]"));
}
