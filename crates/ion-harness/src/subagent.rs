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
    label: Option<String>,
    tools: Option<Vec<String>>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    resume: Option<String>,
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
        if a.prompt.trim().is_empty() || a.prompt.len() > 100 * 1024 {
            return Err(ToolError::InvalidArgs(
                "provide a nonempty task of at most 100 KiB".into(),
            ));
        }
        if let Some(label) = &a.label
            && (label.trim().is_empty()
                || label.chars().count() > 80
                || label.chars().any(char::is_control))
        {
            return Err(ToolError::InvalidArgs(
                "label must be one line of 1–80 characters".into(),
            ));
        }
        let mut child = ChildSession::new(a.prompt);
        child.cwd = a.cwd;
        child.resume = a.resume;
        match a.tools {
            Some(names) => {
                if names.iter().any(|name| name == "subagent") {
                    return Err(ToolError::InvalidArgs(
                        "children cannot delegate; omit subagent from tools".into(),
                    ));
                }
                // The runtime validates the entire selection before opening a child.
                child.tools = Some(names);
            }
            None => {
                let active = ctx.active_tools().ok_or_else(|| {
                    ToolError::InvalidArgs("subagent requires a runtime tool context".into())
                })?;
                // A ceiling, not an explicit selection: on resume this also
                // intersects the saved tools, never restoring write access implicitly.
                let defaults: Vec<_> = crate::selection::read_only_names()
                    .filter(|name| active.spec(name).is_some())
                    .map(str::to_owned)
                    .collect();
                if defaults.is_empty() && child.resume.is_none() {
                    return Err(ToolError::InvalidArgs(
                        "no read-only tools are active; specify tools or [] for reasoning only"
                            .into(),
                    ));
                }
                child.max_tools = Some(defaults);
            }
        }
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
        "ion-coding:subagent:v4".into()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "subagent",
            "Delegate one independent task and wait for its report. A new child has its own context, cannot delegate, and inherits your model and working directory. Verify the report.",
            json!({
                "prompt": {"type": "string", "description": "Self-contained task, constraints, relevant paths and evidence to return, or a follow-up. Up to 100 KiB."},
                "label": {"type": "string", "description": "Optional short title for the terminal, one line up to 80 characters."},
                "tools": {"type": "array", "items": {"type": "string"}, "description": "Omit for active read-only tools (on resume, only previously selected ones). An explicit list selects exactly those active parent tools. Request bash or editing tools explicitly each time. [] means reasoning only."},
                "cwd": {"type": "string", "description": "Existing working directory, absolute or relative to yours."},
                "model": {"type": "string", "description": "Omit to inherit. Only override with a known configured provider/model."},
                "resume": {"type": "string", "description": "Use the resume ID from a saved report for a follow-up. Repeat model and cwd if different from yours. Omit for a fresh child."}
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
            let budget = if out.summary.outcome == TurnOutcome::Completed {
                ctx.byte_budget
            } else {
                ctx.byte_budget.max(512)
            };
            Ok(output(out, budget))
        })
    }
}

fn output(out: ChildOutcome, budget: usize) -> ToolOutput {
    let s = out.summary;
    // Tool-round narration is useful partial evidence, never a final answer.
    let text = match s.outcome {
        TurnOutcome::Completed | TurnOutcome::MaxTokens => s.final_text().unwrap_or_default(),
        _ => &s.text,
    };
    // A completed turn without a report is not evidence the task succeeded.
    // Launch failures are tool errors; a settled child can instead
    // return partial evidence and, when persisted, a continuation handle.
    let (outcome, error) = match &s.outcome {
        TurnOutcome::Completed if !text.trim().is_empty() => ("completed", None),
        TurnOutcome::Completed => ("incomplete", Some("child returned no report")),
        TurnOutcome::Stopped => ("stopped", Some("child stopped")),
        TurnOutcome::Failed(err) => ("incomplete", Some(err.as_str())),
        TurnOutcome::MaxTokens => ("incomplete", Some("child reached its output limit")),
    };
    let mut view = json!({"outcome": outcome, "truncated": false, "text": ""});
    if out.journal.is_some() {
        view["resume"] = json!(out.child_id);
    }
    if let Some(err) = error {
        view["error"] = json!("");
        // Keep the failure actionable and retain the continuation handle over partial narration.
        for key in ["text", "truncated", "outcome", "resume"] {
            if view.to_string().len() + err.len().min(32) <= budget {
                break;
            }
            if let Some(fields) = view.as_object_mut() {
                fields.remove(key);
            }
        }
        let room = budget.saturating_sub(view.to_string().len());
        view["error"] = json!(&err[..preview_len(err, room.min(512))]);
    } else if view.to_string().len() > budget {
        let mut minimal = json!({"outcome": outcome, "truncated": false});
        if out.journal.is_some() {
            minimal["resume"] = json!(out.child_id);
            if minimal.to_string().len() > budget
                && let Some(fields) = minimal.as_object_mut()
            {
                fields.remove("resume");
            }
        }
        view = minimal;
    }
    let diagnostic = error.filter(|err| view["error"] != *err);
    let room = budget.saturating_sub(view.to_string().len());
    let n = if view.get("text").is_some() {
        let n = preview_len(text, room.min(8192));
        view["text"] = json!(&text[..n]);
        n
    } else {
        0
    };
    let truncated =
        diagnostic.is_some() || n < text.len() || matches!(s.outcome, TurnOutcome::MaxTokens);
    if view.get("truncated").is_some() {
        view["truncated"] = json!(truncated);
    }
    // Inspection metadata never displaces the answer or its resume handle.
    let mut model_view = view.to_string();
    let omitted = model_view.len() > budget;
    if omitted {
        model_view = if budget >= 2 {
            "{}".into()
        } else {
            String::new()
        };
    } else if view.get("text").is_some() {
        view["turn"] = json!(s.turn.0);
        view["usage"] = json!(s.usage);
        if let Some(path) = out.journal {
            view["journal"] = json!(path.to_string_lossy());
        }
        let full = view.to_string();
        if full.len() <= budget {
            model_view = full;
        }
    }
    let raw = if let Some(err) = diagnostic {
        let mut buf = err.as_bytes().to_vec();
        if !text.is_empty() {
            buf.extend_from_slice(b"\n\n");
            buf.extend_from_slice(text.as_bytes());
        }
        Some(buf)
    } else {
        (n < text.len()).then(|| text.as_bytes().to_vec())
    };
    ToolOutput {
        model_view,
        truncated: truncated || omitted,
        raw,
        outcome: ion_agent::ToolOutcome::from_error(error.is_some()),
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
            answer_start: Some(0),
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

    let persisted = |outcome| ChildOutcome {
        child_id: "0194f2a0-0000-7000-8000-000000000001".into(),
        journal: Some(PathBuf::from("/tmp/child.db")),
        summary: ion_agent::TurnSummary {
            turn: ion_agent::TurnId(1),
            rev: ion_agent::Seq(1),
            outcome,
            text: "é".repeat(500),
            answer_start: Some(0),
            usage: Default::default(),
        },
    };
    for budget in [96, 128, 512] {
        let out = output(persisted(TurnOutcome::Failed("step limit".into())), budget);
        assert!(out.model_view.len() <= budget);
        let view: Value = serde_json::from_str(&out.model_view).unwrap();
        assert_eq!(view["resume"], "0194f2a0-0000-7000-8000-000000000001");
        assert!(view["error"].as_str().unwrap().contains("step limit"));
    }
    let out = output(persisted(TurnOutcome::Completed), 100);
    assert!(out.model_view.len() <= 100);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["outcome"], "completed");
    assert_eq!(view["resume"], "0194f2a0-0000-7000-8000-000000000001");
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
