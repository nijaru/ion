use std::{path::PathBuf, sync::Arc};

use ion_core::JournalError;
use ion_runtime::{
    ChildOutcome, ChildSession, ResolvedModel, RuntimeError, Tool, ToolContext, ToolError,
    ToolFuture, ToolOutput, ToolSpec, TurnOutcome,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{args, spec};

pub type RouteResolver = Arc<dyn Fn(&str) -> Result<ResolvedModel, String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SubagentTool {
    resolve: Option<RouteResolver>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    prompt: String,
    role: Option<String>,
    #[serde(default)]
    read_only: bool,
    tools: Option<Vec<String>>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    resume: Option<String>,
    max_steps: Option<u32>,
}

impl SubagentTool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_resolver(resolve: RouteResolver) -> Self {
        Self {
            resolve: Some(resolve),
        }
    }

    fn child(&self, a: Args, ctx: &ToolContext) -> Result<ChildSession, ToolError> {
        if a.max_steps.is_some_and(|n| !(1..=64).contains(&n)) {
            return Err(ToolError::InvalidArgs(
                "max_steps must be between 1 and 64".into(),
            ));
        }
        let mut child = ChildSession::new(a.prompt);
        child.cwd = a.cwd;
        child.resume = a.resume;
        child.max_steps = a.max_steps;
        child.tools = if a.read_only {
            let active = ctx.active_tools().ok_or_else(|| {
                ToolError::InvalidArgs("subagent requires a runtime tool context".into())
            })?;
            Some(
                crate::READ_ONLY
                    .into_iter()
                    .chain(["mcp_search"])
                    .filter(|name| {
                        active.get(name).is_some()
                            && a.tools
                                .as_ref()
                                .is_none_or(|names| names.iter().any(|n| n == name))
                    })
                    .map(str::to_owned)
                    .collect(),
            )
        } else {
            a.tools
        };
        child.system_prefix = a.role;
        if let Some(route) = a.model {
            let resolve = self.resolve.as_ref().ok_or_else(|| {
                ToolError::InvalidArgs(format!("no model route resolver for {route:?}"))
            })?;
            child.model = Some(resolve(&route).map_err(|err| {
                ToolError::InvalidArgs(format!("could not resolve model route {route:?}: {err}"))
            })?);
        }
        Ok(child)
    }
}

impl Tool for SubagentTool {
    fn execution_identity(&self) -> String {
        "ion-coding:subagent:v3".into()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "subagent",
            "Delegate a focused, self-contained task to a child session, or continue a saved child by ID. Verify the child's results.",
            json!({
                "prompt": {"type": "string", "description": "Focused task brief or follow-up."},
                "role": {"type": "string", "description": "Instruction to prepend to the child system prompt."},
                "read_only": {"type": "boolean", "default": false, "description": "Expose only active read, grep, find, ls, and mcp_search tools."},
                "tools": {"type": "array", "items": {"type": "string"}, "description": "Restrict the child to these parent tools."},
                "cwd": {"type": "string", "description": "Child working directory, relative to the parent if needed."},
                "model": {"type": "string", "description": "Model route, in provider/model form."},
                "resume": {"type": "string", "description": "Child ID returned by an earlier delegation. Repeat model and cwd when they differ from the parent. Repeat read_only or specify tools if inherited tools differ in schema or replay policy, or would expand access."},
                "max_steps": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Cap on child model steps, bounded by the parent cap."}
            }),
            &["prompt"],
        )
    }

    fn parallel(&self) -> bool {
        true
    }

    fn execute(&self, value: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let child = self.child(args(value)?, &ctx)?;
            let out =
                ctx.spawn_child(child).await.map_err(|err| match err {
                    RuntimeError::Tool(err) => err,
                    RuntimeError::ChildCleanup { .. }
                    | RuntimeError::Journal(
                        JournalError::CommitUncertain(_) | JournalError::Fenced,
                    ) => ToolError::Cleanup(err.to_string()),
                    RuntimeError::InvalidConfig(msg) => ToolError::InvalidArgs(msg),
                    err => ToolError::Failed(err.to_string()),
                })?;
            Ok(output(out, ctx.byte_budget))
        })
    }
}

fn output(out: ChildOutcome, budget: usize) -> ToolOutput {
    let s = out.summary;
    let outcome = match &s.outcome {
        TurnOutcome::Completed => "completed",
        TurnOutcome::Stopped => "stopped",
        TurnOutcome::Failed(_) => "failed",
        TurnOutcome::MaxTokens => "max_tokens",
    };
    let mut view = json!({
        "child_id": out.child_id,
        "outcome": outcome,
        "turn": s.turn.0,
        "usage": s.usage,
        "text": ""
    });
    if let Some(path) = out.journal {
        view["journal"] = json!(path.to_string_lossy());
    }
    if let TurnOutcome::Failed(err) = &s.outcome {
        view["error"] = json!(&err[..err.floor_char_boundary(512)]);
    }
    let mut base = view.to_string();
    if base.len() > budget {
        view = json!({"child_id": view["child_id"], "outcome": outcome, "text": ""});
        base = view.to_string();
    }
    let n = preview_len(&s.text, budget.saturating_sub(base.len()).min(8192));
    let model_view = if base.len() <= budget {
        view["text"] = json!(&s.text[..n]);
        view.to_string()
    } else if budget >= 2 {
        "{}".into()
    } else {
        String::new()
    };
    ToolOutput {
        model_view,
        raw: (n < s.text.len()).then(|| s.text.into_bytes()),
        is_error: matches!(s.outcome, TurnOutcome::Failed(_) | TurnOutcome::Stopped),
        ..ToolOutput::default()
    }
}

fn preview_len(text: &str, budget: usize) -> usize {
    let mut used = 0;
    for (i, ch) in text.char_indices() {
        used += match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if used > budget {
            return i;
        }
    }
    text.len()
}
