#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "runtime/agent.rs"]
mod agent;
#[path = "runtime/child.rs"]
mod child;
#[path = "runtime/compaction.rs"]
mod compaction;
#[path = "runtime/compaction_evidence.rs"]
mod compaction_evidence;
#[path = "runtime/compaction_lifecycle.rs"]
mod compaction_lifecycle;
#[path = "runtime/continuation.rs"]
mod continuation;
#[path = "runtime/custody.rs"]
mod custody;
#[path = "runtime/endurance.rs"]
mod endurance;
#[path = "runtime/extensions.rs"]
mod extensions;
#[path = "runtime/hardening.rs"]
mod hardening;
#[path = "runtime/hooks.rs"]
mod hooks;
#[path = "runtime/human.rs"]
mod human;
#[path = "runtime/images.rs"]
mod images;
#[path = "runtime/inline.rs"]
mod inline;
#[path = "runtime/operator.rs"]
mod operator;
#[path = "runtime/recovery.rs"]
mod recovery;
#[path = "runtime/retry.rs"]
mod retry;
#[path = "runtime/scheduling.rs"]
mod scheduling;
#[path = "runtime/terminal.rs"]
mod terminal;
#[path = "runtime/toolbox.rs"]
mod toolbox;

use ion_agent::{
    ContentPart, Message, ModelId, ModelRef, ProviderId, Response, Role, StopReason, Usage,
};
use serde_json::Value;

#[tokio::test]
async fn providers_without_a_declared_api_receive_only_public_history() {
    use ion_agent::{Runtime, ScriptedProvider};
    use std::sync::Arc;

    let reply = |text: &str, reasoning: &str| Response {
        parts: vec![
            ContentPart::Reasoning {
                text: reasoning.into(),
                sig: None,
                source: None,
            },
            ContentPart::Text(text.into()),
        ],
        ..say(text)
    };
    let script = Arc::new(ScriptedProvider::new([
        reply("first answer", "first private"),
        reply("second answer", "second private"),
        say("third answer"),
    ]));
    let session = Runtime::builder(script.clone(), model())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    session.prompt("first question").await.unwrap();
    let mut other = model();
    other.model.0 = "other-model".into();
    session
        .set_model(script.clone(), other, None, None, None)
        .await
        .unwrap();
    session.prompt("second question").await.unwrap();
    session
        .set_model(script.clone(), model(), None, None, None)
        .await
        .unwrap();
    session.prompt("third question").await.unwrap();
    let reqs = script.requests();
    let reasons = |i: usize| {
        reqs[i]
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|p| match p {
                ContentPart::Reasoning { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(reasons(1).is_empty());
    assert!(reasons(2).is_empty());
    for req in &reqs[1..] {
        assert_eq!(
            req.messages[1].parts.last().unwrap().text(),
            Some("first answer")
        );
    }
    session.close().await.unwrap();
}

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
