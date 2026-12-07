#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "runtime/child.rs"]
mod child;
#[path = "runtime/compaction.rs"]
mod compaction;
#[path = "runtime/compaction_lifecycle.rs"]
mod compaction_lifecycle;
#[path = "runtime/custody.rs"]
mod custody;
#[path = "runtime/extensions.rs"]
mod extensions;
#[path = "runtime/hardening.rs"]
mod hardening;
#[path = "runtime/hooks.rs"]
mod hooks;
#[path = "runtime/images.rs"]
mod images;
#[path = "runtime/operator.rs"]
mod operator;
#[path = "runtime/retry.rs"]
mod retry;
#[path = "runtime/scheduling.rs"]
mod scheduling;
#[path = "runtime/terminal.rs"]
mod terminal;

use ion_runtime::{
    ContentPart, Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason, Usage,
};
use serde_json::Value;

fn model() -> ModelRef {
    ModelRef {
        provider: ProviderId("script".into()),
        model: ModelId("test".into()),
    }
}

fn input(s: &str) -> Message {
    Message {
        role: Role::User,
        parts: vec![ContentPart::Text(s.into())],
    }
}

fn say(s: &str) -> Response {
    Response {
        parts: vec![ContentPart::Text(s.into())],
        stop: StopReason::EndTurn,
        usage: Some(Usage {
            input: 3,
            output: 1,
            ..Usage::default()
        }),
        response_id: None,
    }
}

fn call(id: &str, name: &str, args: Value) -> ContentPart {
    ContentPart::ToolCall {
        id: id.into(),
        name: name.into(),
        args,
        replay: None,
    }
}

fn calls(parts: Vec<ContentPart>) -> Response {
    Response {
        parts,
        stop: StopReason::ToolUse,
        usage: None,
        response_id: None,
    }
}
