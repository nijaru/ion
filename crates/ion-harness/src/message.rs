use std::time::Duration;

use ion_agent::{MailKind, ReplyWait, Tool, ToolContext, ToolError, ToolFuture, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{args, spec, text};

#[derive(Default)]
pub struct MessageTool;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Action {
    List {
        cwd: Option<String>,
    },
    Send {
        to: String,
        message: String,
        #[serde(default)]
        quiet: bool,
    },
    Ask {
        to: String,
        message: String,
        wait_seconds: Option<u64>,
    },
    Reply {
        to: String,
        message: String,
        question: String,
    },
}

impl Tool for MessageTool {
    fn execution_identity(&self) -> String {
        "ion-coding:message:v1".into()
    }

    fn receives_messages(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        spec(
            "message",
            "List live peers, send information, ask for a decision, or reply to a question. List shows sibling task labels when provided. Address by run ID, not label. Use to and message except for list. Background workers: escalate decisions with action=ask and to=parent. Foreground workers: return blockers in your report. Acceptance does not mean read. Replies arrive as separate input even if the wait ends first. Never grants control.",
            json!({
                "action":{"type":"string","enum":["list","send","ask","reply"]},
                "cwd":{"type":"string","description":"List only. Exact absolute workspace or . for yours. Omit for all live peers."},
                "to":{"type":"string","description":"Exact live run ID or parent (your delegator)."},
                "message":{"type":"string","description":"At most 8 KiB."},
                "quiet":{"type":"boolean","description":"Send only. Leave for the next request without waking a waiting agent."},
                "question":{"type":"string","description":"Reply only. ID of the question you received."},
                "wait_seconds":{"type":"integer","minimum":0,"maximum":120,"description":"Ask only. Wait up to this long unless other input arrives. Default 30; use 0 to continue working."}
            }),
            &["action"],
        )
    }

    fn execute(&self, value: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let (to, message, kind, wait) = match args(value)? {
                Action::List { cwd } => {
                    let workspace = cwd
                        .as_deref()
                        .map(|path| {
                            if path == "." {
                                Ok(ctx.cwd.as_path())
                            } else if std::path::Path::new(path).is_absolute() {
                                Ok(std::path::Path::new(path))
                            } else {
                                Err(ToolError::InvalidArgs("cwd must be absolute or .".into()))
                            }
                        })
                        .transpose()?;
                    let parent = ctx.parent_run();
                    let peers: Vec<_> = ctx
                        .peers()
                        .await?
                        .iter()
                        .filter(|p| workspace.is_none_or(|cwd| p.workspace == cwd))
                        .map(|p| {
                            json!({
                                "run": p.run.to_string(),
                                "session": p.session.0,
                                "cwd": p.workspace,
                                "parent": Some(p.run) == parent,
                                "label": p.label.as_deref(),
                            })
                        })
                        .collect();
                    return Ok(text(Value::Array(peers).to_string()));
                }
                Action::Send { to, message, quiet } => (to, message, MailKind::Note { quiet }, 0),
                Action::Reply {
                    to,
                    message,
                    question,
                } => (
                    to,
                    message,
                    MailKind::Reply {
                        question: id(&question)?.to_string(),
                    },
                    0,
                ),
                Action::Ask {
                    to,
                    message,
                    wait_seconds,
                } => {
                    let wait = wait_seconds.unwrap_or(30);
                    if wait > 120 {
                        return Err(ToolError::InvalidArgs("wait_seconds exceeds 120".into()));
                    }
                    (to, message, MailKind::Question, wait)
                }
            };
            let target = if to == "parent" {
                ctx.parent_run()
                    .ok_or_else(|| ToolError::InvalidArgs("no delegating agent".into()))?
            } else {
                id(&to)?
            };
            let receipt = ctx.send_message(target, kind, message).await?;
            let mut out = json!({"id":receipt.id,"accepted":true});
            if wait > 0 {
                out["wait"] = Value::from(
                    match tokio::time::timeout(Duration::from_secs(wait), receipt.wait()).await {
                        Ok(result) => match result {
                            ReplyWait::Cancelled => "cancelled",
                            ReplyWait::Answered => "answered",
                            ReplyWait::Interrupted => "interrupted",
                            ReplyWait::PeerLeft => "peer left",
                        },
                        Err(_) => "timed out",
                    },
                );
            }
            Ok(text(out.to_string()))
        })
    }
}

fn id(raw: &str) -> Result<Uuid, ToolError> {
    Uuid::parse_str(raw).map_err(|_| ToolError::InvalidArgs("expected an exact ID".into()))
}
