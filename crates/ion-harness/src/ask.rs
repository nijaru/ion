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
}

impl Tool for AskTool {
    fn child_restriction(&self) -> Option<&'static str> {
        Some("only the parent can ask the human; omit ask and use message if enabled")
    }

    fn spec(&self) -> ToolSpec {
        crate::spec(
            "ask",
            "Ask the human one blocking question. Replies are recorded and sent to the model, never grants of authority. Do not request secrets.",
            json!({
                "text":{"type":"string","description":"One question, at most 4096 bytes."}
            }),
            &["text"],
        )
    }

    fn supports_policy(&self, _: &ion_agent::Policy) -> bool {
        true
    }

    fn execute(&self, value: Value, ctx: ToolContext) -> ToolFuture<'_> {
        Box::pin(async move {
            let Ask { text } = crate::args(value)?;
            let reply = match self.0.ask(&ctx, text).await? {
                Some(answer) => format!("Human reply: {answer}"),
                None => "Human declined to answer.".into(),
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
