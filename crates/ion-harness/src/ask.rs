use ion_agent::{
    Hook, HookDecision, HookFuture, Human, PreToolCall, Tool, ToolContext, ToolFuture, ToolSpec,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub struct AskTool(pub Human);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    text: String,
    #[serde(default)]
    notify: bool,
}

impl Tool for AskTool {
    fn spec(&self) -> ToolSpec {
        crate::spec(
            "ask",
            "Ask the human a blocking question, or post a nonblocking note with notify=true. Replies are recorded and sent to the model, never grants of authority. Do not request secrets.",
            json!({
                "text":{"type":"string","description":"One question or note, at most 4096 bytes."},
                "notify":{"type":"boolean","description":"Post a note without waiting for an answer."}
            }),
            &["text"],
        )
    }

    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execute(&self, value: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let Ask { text, notify } = crate::args(value)?;
            let reply = if notify {
                self.0.notify(&ctx, text).await?;
                "Note posted; not necessarily read.".into()
            } else {
                match self.0.ask(&ctx, text).await? {
                    Some(answer) => format!("Human reply: {answer}"),
                    None => "Human declined to answer.".into(),
                }
            };
            Ok(crate::text(reply))
        })
    }
}

/// Review agent calls, including nested invocations. Direct operator actions
/// still pass through validation and every other policy hook.
pub struct ReviewBash;

impl Hook for ReviewBash {
    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(async move {
            Ok(
                if call.tool == "bash" && call.origin != ion_agent::ToolOrigin::Operator {
                    HookDecision::RequireApproval {
                        reason: "Review Bash invocation".into(),
                    }
                } else {
                    HookDecision::Allow
                },
            )
        })
    }
}
