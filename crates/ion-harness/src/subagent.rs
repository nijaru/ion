use std::{path::PathBuf, sync::Arc};

use ion_agent::{
    ChildCompletion, ChildOutcome, ChildSession, CommandDisposition, CommandSettlement,
    RuntimeError, SubagentRoutes, Tool, ToolContext, ToolError, ToolFuture, ToolOutcome,
    ToolOutput, ToolSpec, TurnOutcome,
};
use ion_session::JournalError;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{args, spec};

#[derive(Clone, Default)]
pub struct SubagentTool {
    routes: Option<Arc<dyn SubagentRoutes>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    prompt: String,
    #[serde(default)]
    background: bool,
    label: Option<String>,
    tools: Option<Vec<String>>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    thinking: Option<String>,
    resume: Option<String>,
    #[serde(default)]
    fork: bool,
    schema: Option<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Control {
    Models {},
    Status {},
    Steer { run: String, message: String },
    Update { run: String, thinking: String },
    Stop { run: String },
}

fn effort(label: &str) -> Result<ion_ai::Effort, ToolError> {
    ion_ai::Effort::levels()
        .find(|e| e.label() == label)
        .ok_or_else(|| ToolError::InvalidArgs("invalid thinking level".into()))
}

fn models(ctx: &ToolContext, routes: Option<&dyn SubagentRoutes>) -> ToolOutput {
    let routes = routes.map(SubagentRoutes::list).unwrap_or_default();
    // A session can switch models without rebuilding the tool.
    let current = ctx
        .active_model()
        .map(|m| format!("{}/{}", m.provider.0, m.model.0));
    let mut entries = Vec::new();
    // Reserve the envelope and count escaped strings and separators, not just IDs.
    let mut used = r#"{"models":[],"truncated":true}"#.len();
    let total = routes.len();
    for m in routes {
        let entry = json!({
            "id": m.id, "active": current.as_ref().map_or(m.active, |id| id == &m.id),
            "efforts": m.efforts.into_iter().map(ion_ai::Effort::label).collect::<Vec<_>>(),
            "default_effort": m.default_effort.map(ion_ai::Effort::label),
        });
        let Ok(bytes) = ion_ai::json_len(&entry) else {
            break;
        };
        used += bytes + usize::from(!entries.is_empty());
        // The final entry changes `true` to `false`, costing one byte.
        if used + usize::from(entries.len() + 1 == total) > ctx.byte_budget {
            break;
        }
        entries.push(entry);
    }
    let truncated = entries.len() < total;
    let view = json!({"models":entries, "truncated":truncated}).to_string();
    if view.len() <= ctx.byte_budget {
        return ToolOutput {
            model_view: view,
            truncated,
            ..Default::default()
        };
    }
    // The budget cannot even hold the empty envelope.
    ToolOutput {
        model_view: [r#"{"truncated":true}"#, "{}"]
            .into_iter()
            .find(|s| s.len() <= ctx.byte_budget)
            .unwrap_or_default()
            .into(),
        truncated: true,
        ..Default::default()
    }
}

impl Control {
    async fn execute(
        self,
        ctx: &ToolContext,
        routes: Option<&dyn SubagentRoutes>,
    ) -> Result<ToolOutput, ToolError> {
        let target = |id: &str| {
            ctx.delegations()?
                .into_iter()
                .find(|a| a.id().to_string() == id)
                .ok_or_else(|| ToolError::InvalidArgs("not a live run of this session".into()))
        };
        let mut out = ToolOutput::default();
        out.model_view = match self {
            Self::Models {} => return Ok(models(ctx, routes)),
            Self::Status {} => Value::Array(ctx.delegations()?.iter().map(|a| json!({
                "run": a.id().to_string(), "session": a.session().0, "stopping": a.stopping(),
                "label": a.label(), "background": a.background(),
            })).collect()),
            Self::Update { run, thinking } => {
                target(&run)?.set_effort(effort(&thinking)?, &ctx.cancel).await.map_err(runtime_error)?;
                json!({"run":run, "thinking":thinking, "updated":true})
            }
            Self::Stop { run } => {
                let agent = target(&run)?;
                agent.request_stop();
                out.outcome = ToolOutcome::StopRequested(agent.id());
                json!({"run":run, "stop_requested":true})
            }
            Self::Steer { run, message } => {
                if message.trim().is_empty() || message.len() > 100 * 1024 {
                    return Err(ToolError::InvalidArgs("provide a nonempty correction of at most 100 KiB".into()));
                }
                target(&run)?.steer_guarded(format!("Correction from supervising agent:\n{message}"), &ctx.cancel).await.map_err(runtime_error)?;
                json!({"run":run, "queued":true})
            }
        }.to_string();
        Ok(out)
    }
}

impl SubagentTool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_routes(routes: Arc<dyn SubagentRoutes>) -> Self {
        Self {
            routes: Some(routes),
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
        if a.fork && a.resume.is_some() {
            return Err(ToolError::InvalidArgs(
                "fork and resume are mutually exclusive".into(),
            ));
        }
        let mut child = ChildSession::new(a.prompt);
        child.fork = a.fork;
        child.label = a.label;
        child.effort = a.thinking.as_deref().map(effort).transpose()?;
        child.cwd = a.cwd;
        child.resume = a.resume;
        child.routes = self.routes.clone();
        child.schema = a.schema;
        child.tools = a.tools;
        if child.tools.is_none() {
            let active = ctx.active_tools().ok_or_else(|| {
                ToolError::InvalidArgs("subagent requires a runtime tool context".into())
            })?;
            // A ceiling, not an explicit selection: on resume this also
            // intersects the saved tools, never restoring write access implicitly.
            child.max_tools = Some(
                crate::selection::child_defaults(|name| active.has(name))
                    .map(str::to_owned)
                    .collect(),
            );
        }
        if let Some(route) = a.model {
            let routes = self.routes.as_ref().ok_or_else(|| {
                ToolError::InvalidArgs(format!("no model route resolver for {route:?}"))
            })?;
            // The operator can name a built-in for compaction. A model may
            // delegate only to destinations advertised by this tool.
            if !routes.list().iter().any(|entry| entry.id == route) {
                return Err(ToolError::InvalidArgs(format!(
                    "unknown route {route}; choose a configured model"
                )));
            }
            child.model = Some(routes.resolve(&route).map_err(|err| {
                ToolError::InvalidArgs(format!("could not resolve model route {route:?}: {err}"))
            })?);
        }
        Ok(child)
    }
}

impl Tool for SubagentTool {
    fn facts(&self, args: &Value) -> ion_session::ToolFacts {
        crate::facts::label(args, &["action", "label", "prompt", "resume"])
    }

    fn child_restriction(&self) -> Option<&'static str> {
        Some("children cannot delegate; omit subagent from tools")
    }

    fn execution_identity(&self) -> String {
        "ion-coding:subagent:v7".into()
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "subagent",
            "Provide prompt to delegate one task. Wait by default; background returns a run ID and delivers the report automatically. A child cannot delegate or ask the human. Stock defaults give workers only read; pass known paths unless file search tools are enabled. New children inherit model and cwd but no history unless fork is true. Use action alone to list configured models and thinking levels (models) or live runs (status). Use stop with run, steer with run and message, or update with run and thinking for future requests only.",
            json!({
                "action": {"type":"string","enum":["models","status","steer","update","stop"],"description":"Discovery or control only. Omit when delegating."},
                "run": {"type":"string","description":"Live run ID, not a saved resume ID."},
                "message": {"type":"string","description":"Correction for a running agent."},
                "fork": {"type":"boolean", "default":false, "description":"Copy settled parent history before this turn, not the current request or tool calls. Does not grant tools. Cannot combine with resume."},
                "background": {"type":"boolean","description":"Continue working while the child runs. Reports arrive automatically; do not poll."},
                "schema": {"type":"object", "description":"Optional JSON Schema with type object, at most 16 KiB. The child must call reply; the result includes reply instead of prose. Repeat on resume. Works with tools: []."},
                "prompt": {"type": "string", "description": "Self-contained task, constraints, relevant paths and evidence to return, or a follow-up. Up to 100 KiB."},
                "label": {"type": "string", "description": "Optional task label visible to siblings, one line up to 80 characters. Use distinct labels for collaborative work."},
                "tools": {"type": "array", "items": {"type": "string"}, "description": "Omit for active read-only tools and message if enabled (on resume, only previously selected ones). Select only active parent tools except ask and subagent. Include message if enabled for background questions. Request bash or editing tools explicitly each time. [] means reasoning only."},
                "cwd": {"type": "string", "description": "Existing working directory, absolute or relative to yours."},
                "model": {"type": "string", "description": "Omit to inherit. Only override with a known configured provider/model."},
                "thinking": {"type": "string", "enum": ion_ai::Effort::levels().map(ion_ai::Effort::label).collect::<Vec<_>>(), "description": "Override effort for this call only. Changing models uses the new route's default; otherwise inherit the parent's level on its route. Repeat overrides on resume."},
                "resume": {"type": "string", "description": "Use the resume ID from a saved report for a follow-up. Omit model and cwd to reuse the child's saved route and workspace. Omit for a fresh child."}
            }),
            &[],
        )
    }

    fn parallel(&self) -> bool {
        true
    }

    fn execute(&self, value: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            if value.get("action").is_some() {
                let control: Control = args(value)?;
                return control.execute(&ctx, self.routes.as_deref()).await;
            }
            let a: Args = args(value)?;
            let background = a.background;
            let child = self.child(a, &ctx)?;
            if background {
                let run = ctx
                    .delegate(child, |result, budget| match result {
                        Ok(out) => output(out, budget),
                        Err(failure) => ToolOutput {
                            model_view: child_diagnostic(failure),
                            ..Default::default()
                        },
                    })
                    .await
                    .map_err(runtime_error)?
                    .id();
                return Ok(ToolOutput {
                    model_view: json!({"run":run.to_string(), "outcome":"accepted"}).to_string(),
                    outcome: ToolOutcome::Yielded(run),
                    ..ToolOutput::default()
                });
            }
            let out = ctx.spawn_child(child).await.map_err(runtime_error)?;
            let budget = match &out.completion {
                ChildCompletion::Finished(s) if s.outcome == TurnOutcome::Completed => {
                    ctx.byte_budget
                }
                _ => ctx.byte_budget.max(512),
            };
            Ok(output(&out, budget))
        })
    }
}

fn runtime_error(err: RuntimeError) -> ToolError {
    match err {
        RuntimeError::SavedChild(failure) => child_error(&failure),
        RuntimeError::Tool(err) => err,
        RuntimeError::WithCleanup { .. }
        | RuntimeError::Journal(JournalError::CommitUncertain(_) | JournalError::Fenced) => {
            ToolError::Cleanup(err.to_string())
        }
        RuntimeError::InvalidConfig(msg) => ToolError::InvalidArgs(msg),
        err => ToolError::Failed(err.to_string()),
    }
}

fn child_error(failure: &ion_agent::SavedChildError) -> ToolError {
    let diagnostic = child_diagnostic(failure);
    if failure.uncertain() {
        // The child worker already recorded cleanup under the parent lease.
        ToolError::Unknown(diagnostic)
    } else {
        ToolError::Failed(diagnostic)
    }
}

fn child_diagnostic(failure: &ion_agent::SavedChildError) -> String {
    let mut view = if failure.uncertain() {
        json!({"outcome": "unknown", "child_id": failure.child_id, "error": ""})
    } else {
        json!({"outcome": "incomplete", "resume": failure.child_id, "error": ""})
    };
    if let Some(commands) = failure
        .close
        .as_ref()
        .and_then(|r| command_summary(&r.commands))
    {
        view["commands"] = commands;
    }
    // Room reserves 512 bytes even when siblings exhausted the batch. Keep
    // the diagnostic valid JSON and the ID intact for detached inspection.
    let error = failure.source.to_string();
    view["truncated"] = json!(false);
    let room = 512usize.saturating_sub(view.to_string().len());
    let (prefix, _) = ion_ai::json_prefix(&error, room);
    view["error"] = json!(prefix);
    view["truncated"] = json!(prefix.len() < error.len());
    view.to_string()
}

fn command_summary(commands: &[CommandSettlement]) -> Option<Value> {
    let (mut interrupted, mut exited, mut failed, mut stopped, mut unknown) = (0usize, 0, 0, 0, 0);
    for cmd in commands.iter().filter(|c| c.model_launched) {
        match cmd.disposition {
            CommandDisposition::InterruptedOnClose => interrupted += 1,
            CommandDisposition::Exited => exited += 1,
            CommandDisposition::Failed => failed += 1,
            CommandDisposition::PreviouslyStopped => stopped += 1,
            CommandDisposition::Unknown => unknown += 1,
        }
    }
    if interrupted + exited + failed + stopped + unknown == 0 {
        return None;
    }
    let mut map = serde_json::Map::new();
    if interrupted > 0 {
        map.insert("interrupted_on_close".into(), json!(interrupted));
    }
    if exited > 0 {
        map.insert("uncollected_exited".into(), json!(exited));
    }
    if failed > 0 {
        map.insert("uncollected_failed".into(), json!(failed));
    }
    if stopped > 0 {
        map.insert("previously_stopped".into(), json!(stopped));
    }
    if unknown > 0 {
        map.insert("unknown".into(), json!(unknown));
    }
    Some(Value::Object(map))
}

fn output(out: &ChildOutcome, budget: usize) -> ToolOutput {
    let commands = command_summary(&out.close.commands);
    if let Some(summary) = out.summary()
        && let Some(reply) = &summary.reply
        && matches!(
            summary.outcome,
            TurnOutcome::Completed | TurnOutcome::Failed(_)
        )
    {
        let mut view = json!({"outcome":"completed", "reply":reply});
        if let TurnOutcome::Failed(error) = &summary.outcome {
            view["outcome"] = json!("incomplete");
            view["error"] = json!(error);
        }
        if out.journal.is_some() {
            view["resume"] = json!(out.child_id);
        }
        if let Some(commands) = commands {
            view["commands"] = commands;
        }
        let model_view = view.to_string();
        if model_view.len() <= budget {
            return ToolOutput {
                model_view,
                outcome: ToolOutcome::from_error(summary.outcome != TurnOutcome::Completed),
                ..Default::default()
            };
        }
        // Never return malformed or silently partial JSON as a successful answer.
        if let Some(fields) = view.as_object_mut() {
            fields.remove("reply");
        }
        view["outcome"] = json!("incomplete");
        let error = match &summary.outcome {
            TurnOutcome::Failed(error) => error.as_str(),
            _ => "reply exceeds output budget",
        };
        view["truncated"] = json!(true);
        view["error"] = json!("");
        let room = budget.saturating_sub(view.to_string().len());
        view["error"] = json!(ion_ai::json_prefix(error, room).0);
        return ToolOutput {
            model_view: view.to_string(),
            truncated: true,
            raw: Some(model_view.into_bytes()),
            outcome: ToolOutcome::Failure,
            ..Default::default()
        };
    }
    let (text, outcome, error, tool_outcome, max_tokens, meta) = match &out.completion {
        ChildCompletion::Finished(s) => {
            // Tool-round narration is useful partial evidence, never a final answer.
            let text = match s.outcome {
                TurnOutcome::Completed | TurnOutcome::MaxTokens => {
                    s.final_text().unwrap_or_default()
                }
                _ => &s.text,
            };
            // A completed turn without a report is not evidence the task succeeded.
            // Launch failures are tool errors; a settled child can instead
            // return partial evidence and, when persisted, a continuation handle.
            let (outcome, error, status) = match &s.outcome {
                TurnOutcome::Completed if !text.trim().is_empty() => {
                    ("completed", None, ToolOutcome::Success)
                }
                TurnOutcome::Completed => (
                    "incomplete",
                    Some("child returned no report"),
                    ToolOutcome::Failure,
                ),
                TurnOutcome::Stopped => {
                    ("stopped", Some("child stopped"), ToolOutcome::Interrupted)
                }
                TurnOutcome::Failed(err) => {
                    ("incomplete", Some(err.as_str()), ToolOutcome::Failure)
                }
                TurnOutcome::MaxTokens => (
                    "incomplete",
                    Some("child reached its output limit"),
                    ToolOutcome::Failure,
                ),
            };
            (
                text,
                outcome,
                error,
                status,
                matches!(s.outcome, TurnOutcome::MaxTokens),
                Some((s.turn.0, s.usage)),
            )
        }
        ChildCompletion::Cancelled => (
            "",
            "stopped",
            Some("child stopped"),
            ToolOutcome::Interrupted,
            false,
            None,
        ),
    };
    let mut view = json!({"outcome": outcome, "truncated": false, "text": ""});
    if out.journal.is_some() {
        view["resume"] = json!(out.child_id);
    }
    // Reserve command-termination disclosure ahead of partial narration.
    if let Some(commands) = &commands {
        view["commands"] = commands.clone();
    }
    if let Some(err) = error {
        view["error"] = json!("");
        // Keep the failure actionable and retain the continuation handle over partial narration.
        for key in ["text", "truncated", "outcome", "commands", "resume"] {
            if view.to_string().len() + err.len().min(32) <= budget {
                break;
            }
            if let Some(fields) = view.as_object_mut() {
                fields.remove(key);
            }
        }
        let room = budget.saturating_sub(view.to_string().len());
        view["error"] = json!(ion_ai::json_prefix(err, room.min(512)).0);
    } else if view.to_string().len() > budget {
        let mut minimal = json!({"outcome": outcome, "truncated": false});
        if let Some(commands) = &commands {
            minimal["commands"] = commands.clone();
            if minimal.to_string().len() > budget
                && let Some(fields) = minimal.as_object_mut()
            {
                fields.remove("commands");
            }
        }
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
        let (prefix, _) = ion_ai::json_prefix(text, room.min(8192));
        view["text"] = json!(prefix);
        prefix.len()
    } else {
        0
    };
    let truncated = diagnostic.is_some() || n < text.len() || max_tokens;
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
        if let Some((turn, usage)) = meta {
            view["turn"] = json!(turn);
            view["usage"] = json!(usage);
        }
        if let Some(path) = &out.journal {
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
    let evidence = if !omitted && view["text"].is_string() {
        let summary = ["error", "text", "outcome"]
            .into_iter()
            .filter_map(|key| view[key].as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        ion_session::ToolEvidence::summary(summary)
    } else {
        Default::default()
    };
    ToolOutput {
        evidence,
        model_view,
        truncated: truncated || omitted,
        raw,
        outcome: tool_outcome,
        ..ToolOutput::default()
    }
}

#[test]
fn child_errors_keep_identity_and_uncertainty_inside_the_diagnostic_budget() {
    let mut failure = ion_agent::SavedChildError {
        child_id: "0194f2a0-0000-7000-8000-000000000002".into(),
        journal: "child.db".into(),
        source: ToolError::Failed("recovery incomplete".into()).into(),
        close: Some(ion_agent::CloseReport {
            commands: vec![CommandSettlement {
                id: uuid::Uuid::nil(),
                model_launched: true,
                disposition: CommandDisposition::Unknown,
            }],
            cleanup_errors: vec![],
        }),
    };
    let ToolError::Failed(body) = child_error(&failure) else {
        panic!()
    };
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["resume"], failure.child_id);
    assert_eq!(view["truncated"], false);

    // A clean close cannot resolve a lost acknowledgement.
    failure.source = JournalError::CommitUncertain("lost ack\n🦀\"".repeat(200)).into();
    let ToolError::Unknown(body) = child_error(&failure) else {
        panic!()
    };
    assert!(body.len() <= 512);
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["child_id"], failure.child_id);
    assert_eq!(view["commands"]["unknown"], 1);
    assert_eq!(view["truncated"], true);
    assert!(view.get("resume").is_none());
}

#[test]
fn partial_children_and_tight_failures_are_explicit() {
    let child = |outcome| ChildOutcome {
        child_id: "child".into(),
        journal: None,
        close: Default::default(),
        completion: ChildCompletion::Finished(ion_agent::TurnSummary {
            turn: ion_agent::TurnId(1),
            rev: ion_agent::Seq(1),
            outcome,
            operator_status: None,
            agent_error: None,
            text: "x".repeat(9000),
            reply: None,
            answer_start: Some(0),
            usage: Default::default(),
        }),
    };
    let err = "é".repeat(300);
    let mut failed = child(TurnOutcome::Failed(err.clone()));
    if let ChildCompletion::Finished(s) = &mut failed.completion {
        s.text.clear();
    }
    let out = output(&failed, 16384);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["truncated"], true);
    assert!(out.truncated);
    assert_eq!(out.raw.unwrap(), err.as_bytes());

    let stopped = output(&child(TurnOutcome::Stopped), 16384);
    assert_eq!(stopped.outcome, ToolOutcome::Interrupted);
    assert!(stopped.model_view.contains("child stopped"));

    let out = output(&child(TurnOutcome::MaxTokens), 16384);
    assert!(out.is_error());
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["truncated"], true);
    assert_eq!(view["text"].as_str().unwrap().len(), 8192);
    let out = output(&child(TurnOutcome::Failed("bad\ninput".repeat(50))), 48);
    assert!(out.model_view.len() <= 48);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert!(view["error"].as_str().unwrap().starts_with("bad"));

    let persisted = |outcome| ChildOutcome {
        child_id: "0194f2a0-0000-7000-8000-000000000001".into(),
        journal: Some(PathBuf::from("/tmp/child.db")),
        close: Default::default(),
        completion: ChildCompletion::Finished(ion_agent::TurnSummary {
            turn: ion_agent::TurnId(1),
            rev: ion_agent::Seq(1),
            outcome,
            operator_status: None,
            agent_error: None,
            text: "é".repeat(500),
            reply: None,
            answer_start: Some(0),
            usage: Default::default(),
        }),
    };
    for budget in [96, 128, 512] {
        let out = output(&persisted(TurnOutcome::Failed("offline".into())), budget);
        assert!(out.model_view.len() <= budget);
        let view: Value = serde_json::from_str(&out.model_view).unwrap();
        assert_eq!(view["resume"], "0194f2a0-0000-7000-8000-000000000001");
        assert_eq!(view["error"], "offline");
    }
    let out = output(&persisted(TurnOutcome::Completed), 100);
    assert!(out.model_view.len() <= 100);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["outcome"], "completed");
    assert_eq!(view["resume"], "0194f2a0-0000-7000-8000-000000000001");

    // Terminated yielded commands are disclosed ahead of narration.
    let mut with_cmd = persisted(TurnOutcome::Completed);
    with_cmd.close.commands.push(CommandSettlement {
        id: uuid::Uuid::nil(),
        model_launched: true,
        disposition: CommandDisposition::InterruptedOnClose,
    });
    let out = output(&with_cmd, 256);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["outcome"], "completed");
    assert_eq!(view["commands"]["interrupted_on_close"], 1);
    assert_eq!(view["resume"], "0194f2a0-0000-7000-8000-000000000001");

    // Cancelled persisted child keeps its resume handle and Interrupted outcome.
    let cancelled = ChildOutcome {
        child_id: "0194f2a0-0000-7000-8000-000000000002".into(),
        journal: Some(PathBuf::from("/tmp/cancelled.db")),
        close: Default::default(),
        completion: ChildCompletion::Cancelled,
    };
    let out = output(&cancelled, 512);
    assert_eq!(out.outcome, ToolOutcome::Interrupted);
    let view: Value = serde_json::from_str(&out.model_view).unwrap();
    assert_eq!(view["outcome"], "stopped");
    assert_eq!(view["resume"], "0194f2a0-0000-7000-8000-000000000002");
}
