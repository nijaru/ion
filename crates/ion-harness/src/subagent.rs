use std::{path::PathBuf, sync::Arc};

use ion_agent::{
    ChildOutcome, ChildSession, ResolvedModel, RuntimeError, Tool, ToolContext, ToolError,
    ToolFuture, ToolOutput, ToolSpec, TurnOutcome,
};
use ion_session::JournalError;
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
        if a.read_only {
            let active = ctx.active_tools().ok_or_else(|| {
                ToolError::InvalidArgs("subagent requires a runtime tool context".into())
            })?;
            let read_only = |names: Option<&[String]>| -> Vec<String> {
                crate::READ_ONLY
                    .iter()
                    .copied()
                    .filter(|name| {
                        active.get(name).is_some()
                            && names.is_none_or(|list| list.iter().any(|n| n == name))
                    })
                    .map(str::to_owned)
                    .collect()
            };
            if let Some(names) = a.tools.as_deref() {
                child.tools = Some(read_only(Some(names)));
            } else {
                // Keep `child.tools` unset so resuming a read-only child still
                // intersects its previously saved tool names with the read-only ceiling.
                child.max_tools = Some(read_only(None));
            }
        } else {
            child.tools = a.tools;
        }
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
                "read_only": {"type": "boolean", "default": false, "description": "Limit the child to active read-only tools, including bounded Python when enabled."},
                "tools": {"type": "array", "items": {"type": "string"}, "description": "Restrict the child to these parent tools."},
                "cwd": {"type": "string", "description": "Child working directory, relative to the parent if needed."},
                "model": {"type": "string", "description": "Model route, in provider/model form."},
                "resume": {"type": "string", "description": "Child ID returned by an earlier delegation. Repeat model and cwd when they differ from the parent. Defaults to the child’s previous tool names still available in the parent."},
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
        "truncated": false,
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
        view = json!({"child_id": view["child_id"], "outcome": outcome, "text": "", "truncated": false});
        if let TurnOutcome::Failed(err) = &s.outcome {
            view["error"] = json!("");
            if view.to_string().len() + err.len().min(64) > budget {
                view = json!({"outcome": outcome, "error":"", "truncated":false});
            }
            if view.to_string().len() + err.len().min(8) > budget {
                view = json!({"error":"", "truncated":false});
            }
            if view.to_string().len() + err.len().min(8) > budget {
                view = json!({"error":""});
            }
            let room = budget.saturating_sub(view.to_string().len());
            view["error"] = json!(&err[..preview_len(err, room.min(512))]);
        }
        if view.to_string().len() > budget && !matches!(s.outcome, TurnOutcome::Failed(_)) {
            view = json!({"outcome":outcome, "truncated":false});
        }
        base = view.to_string();
    }
    let diagnostic = match &s.outcome {
        TurnOutcome::Failed(err) if base.len() > budget || view["error"] != *err => Some(err),
        _ => None,
    };
    let mut truncated = diagnostic.is_some() || matches!(s.outcome, TurnOutcome::MaxTokens);
    let mut n = 0;
    let model_view = if base.len() <= budget {
        if view.get("text").is_some() {
            n = preview_len(&s.text, budget.saturating_sub(base.len()).min(8192));
            view["text"] = json!(&s.text[..n]);
        }
        truncated |= n < s.text.len();
        if view.get("truncated").is_some() {
            view["truncated"] = json!(truncated);
        }
        view.to_string()
    } else if budget >= 2 {
        "{}".into()
    } else {
        String::new()
    };
    let raw = if let Some(err) = diagnostic {
        let mut buf = err.as_bytes().to_vec();
        if !s.text.is_empty() {
            buf.extend_from_slice(b"\n\n");
            buf.extend_from_slice(s.text.as_bytes());
        }
        Some(buf)
    } else {
        (n < s.text.len()).then(|| s.text.into_bytes())
    };
    ToolOutput {
        model_view,
        truncated: truncated || base.len() > budget,
        raw,
        outcome: ion_agent::ToolOutcome::from_error(!matches!(s.outcome, TurnOutcome::Completed)),
        ..ToolOutput::default()
    }
}

#[test]
fn partial_children_and_tight_failures_are_explicit() {
    let child = |outcome| ChildOutcome {
        child_id: "child".into(),
        journal: None,
        summary: ion_agent::TurnSummary {
            turn: ion_agent::TurnId(1),
            rev: ion_agent::Seq(1),
            outcome,
            text: "x".repeat(9000),
            usage: Default::default(),
        },
    };
    let err = "é".repeat(300);
    let mut failed = child(TurnOutcome::Failed(err.clone()));
    failed.summary.text.clear();
    let out = output(failed, 16384);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["truncated"], true);
    assert!(out.truncated);
    assert_eq!(out.raw.unwrap(), err.as_bytes());

    let out = output(child(TurnOutcome::MaxTokens), 16384);
    assert!(out.is_error());
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["truncated"], true);
    assert_eq!(view["text"].as_str().unwrap().len(), 8192);
    let out = output(child(TurnOutcome::Failed("bad\ninput".repeat(50))), 48);
    assert!(out.model_view.len() <= 48);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert!(view["error"].as_str().unwrap().starts_with("bad"));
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
