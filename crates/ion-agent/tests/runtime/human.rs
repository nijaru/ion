use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{call, calls, extensions::spec, input, model, say};
use ion_agent::{
    Decision, DecisionInbox, Entry, Hook, HookDecision, HookFuture, HookPipeline, HumanRequest,
    PreToolCall, RequestKind, Runtime, ScriptedProvider, Seq, ToolContext, ToolOutput, TurnOutcome,
    fn_tool,
};
use serde_json::{Value, json};

async fn pending(inbox: &DecisionInbox) -> Arc<HumanRequest> {
    let mut changes = inbox.subscribe();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(r) = inbox.pending().pop() {
                return r;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn interrupted_question_cannot_answer_a_replacement_with_the_same_provider_id() {
    let inbox = DecisionInbox::default();
    let human = inbox.sender();
    let ask = fn_tool(spec("ask"), move |_: Value, ctx: ToolContext| {
        let human = human.clone();
        async move {
            let answer = human.ask(&ctx, "Choose".into()).await?;
            Ok(ToolOutput {
                model_view: answer.unwrap_or_default(),
                ..Default::default()
            })
        }
    });
    let question = calls(vec![call("same", "ask", json!({}))]);
    let session = Runtime::builder(
        ScriptedProvider::new([question.clone(), question, say("done")]),
        model(),
    )
    .tools(vec![Arc::new(ask)])
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let run = session.submit(input("one")).await.unwrap();
    let first = pending(&inbox).await;
    assert!(inbox.has_pending());
    assert_eq!(&first.session, session.id());
    assert!(matches!(first.kind, RequestKind::Question { .. }));
    assert!(inbox.respond(first.id, Decision::AllowOnce).is_err());
    assert!(run.request_stop().await.unwrap());
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Stopped);
    assert!(!inbox.has_pending());
    let run = session.submit(input("two")).await.unwrap();
    let second = pending(&inbox).await;
    assert_ne!(first.id, second.id);
    assert!(
        inbox
            .respond(first.id, Decision::Answer("late".into()))
            .is_err()
    );
    assert!(
        inbox
            .respond(second.id, Decision::Answer(" ".into()))
            .is_err()
    );
    inbox
        .respond(second.id, Decision::Answer("fresh".into()))
        .unwrap();
    assert!(
        inbox
            .respond(second.id, Decision::Answer("again".into()))
            .is_err()
    );
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
    let records = session.page(Seq(0), 64).await.unwrap();
    assert!(
        records
            .iter()
            .any(|r| matches!(&r.entry, Entry::ToolResult{model_view, ..} if model_view=="fresh"))
    );
    session.close().await.unwrap();
}

struct Gate(Arc<AtomicBool>);
impl Hook for Gate {
    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(async move {
            Ok(if call.tool != "inner" {
                HookDecision::Allow
            } else if self.0.load(Ordering::SeqCst) {
                HookDecision::Deny("authority revoked".into())
            } else {
                HookDecision::RequireApproval {
                    reason: "confirm inner".into(),
                }
            })
        })
    }
}

#[tokio::test]
async fn delegated_tools_cannot_contact_the_human_but_still_require_approval() {
    let inbox = DecisionInbox::default();
    let human = inbox.sender();
    let contact = fn_tool(spec("contact"), move |_: Value, ctx: ToolContext| {
        let human = human.clone();
        async move {
            assert!(matches!(
                human.ask(&ctx, "Choose".into()).await,
                Err(ion_agent::ToolError::Denied(_))
            ));
            ctx.invoke_tool("inner", json!({})).await
        }
    });
    let spawn = fn_tool(spec("spawn"), |_: Value, ctx: ToolContext| async move {
        ctx.spawn_child(ion_agent::ChildSession {
            tools: Some(vec!["contact".into(), "inner".into()]),
            ..ion_agent::ChildSession::new("worker")
        })
        .await
        .unwrap();
        Ok(ToolOutput::default())
    });
    let gate = Gate(Arc::new(AtomicBool::new(false)));
    let session = Runtime::builder(
        ScriptedProvider::new([
            calls(vec![call("s", "spawn", json!({}))]),
            calls(vec![call("c", "contact", json!({}))]),
            say("worker done"),
            say("done"),
        ]),
        model(),
    )
    .tools(vec![
        Arc::new(spawn),
        Arc::new(contact),
        super::extensions::unit("inner"),
    ])
    .hooks(HookPipeline::new(vec![Arc::new(gate)]))
    .approval(inbox.sender())
    .build()
    .unwrap()
    .open_memory()
    .await
    .unwrap();
    let run = session.submit(input("review")).await.unwrap();
    let request = pending(&inbox).await;
    assert_ne!(&request.session, session.id());
    assert!(matches!(&request.kind, RequestKind::Approval { call, .. } if call.tool == "inner"));
    inbox.respond(request.id, Decision::Deny).unwrap();
    assert_eq!(run.wait().await.unwrap().outcome, TurnOutcome::Completed);
    assert!(inbox.pending().is_empty());
    session.close().await.unwrap();
}

#[tokio::test]
async fn nested_approval_rechecks_authority_and_lost_host_fails_closed() {
    for revoke in [true, false] {
        let inbox = DecisionInbox::default();
        let revoked = Arc::new(AtomicBool::new(false));
        let outer = fn_tool(spec("outer"), |_: Value, ctx: ToolContext| async move {
            ctx.invoke_tool("inner", json!({"n":7})).await
        });
        let session = Runtime::builder(
            ScriptedProvider::new([calls(vec![call("outer", "outer", json!({}))]), say("done")]),
            model(),
        )
        .tools(vec![Arc::new(outer), super::extensions::unit("inner")])
        .hooks(HookPipeline::new(vec![Arc::new(Gate(revoked.clone()))]))
        .approval(inbox.sender())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
        let run = session.submit(input("review")).await.unwrap();
        let request = pending(&inbox).await;
        assert!(
            matches!(&request.kind, RequestKind::Approval{call, ..} if call.parent.is_some() && call.args == json!({"n":7}))
        );
        assert!(
            inbox
                .respond(request.id, Decision::Answer("allow".into()))
                .is_err()
        );
        if revoke {
            revoked.store(true, Ordering::SeqCst);
            inbox.respond(request.id, Decision::AllowOnce).unwrap();
            assert!(!inbox.has_pending());
            assert!(inbox.respond(request.id, Decision::AllowOnce).is_err());
        } else {
            drop(inbox);
        }
        tokio::time::timeout(Duration::from_secs(5), run.wait())
            .await
            .unwrap()
            .unwrap();
        let records = session.page(Seq(0), 64).await.unwrap();
        assert!(
            !records
                .iter()
                .any(|r| matches!(&r.entry, Entry::ChildToolIntent { .. }))
        );
        let why = if revoke {
            "authority revoked"
        } else {
            "host closed"
        };
        assert!(records.iter().any(
            |r| matches!(&r.entry, Entry::ToolResult{model_view, ..} if model_view.contains(why))
        ));
        session.close().await.unwrap();
    }
}
