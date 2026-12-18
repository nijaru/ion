use super::*;
use ion_ai::{ContentPart, Message, ModelContext, ModelId, ProviderId, Response, Role, ToolSpec};
use ion_session::{
    AppliedStep, Authority, Committed, ContextConfig, Effect, Event, Journal, MemJournal,
    ReplayPolicy, Seq, SessionId, ToolFingerprint, ToolStatus, TurnMachine, WallMs,
};
use serde_json::json;
use std::{
    cell::Cell,
    future::poll_fn,
    pin::pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

fn apply(journal: &mut MemJournal, event: Event) -> AppliedStep {
    let step = TurnMachine::step(&journal.head().unwrap(), None, event).unwrap();
    let Committed::Applied(applied) = step.commit_with(|p| journal.commit(p)).unwrap() else {
        panic!("expected fresh commit");
    };
    applied
}

#[test]
fn local_preflight_binds_the_sent_tools_and_commits_only_authorized_calls() {
    let mut journal = MemJournal::new(SessionId("local".into()));
    let model = ModelRef {
        provider: ProviderId("offline".into()),
        model: ModelId("script".into()),
    };
    let read = ToolSpec {
        name: "read".into(),
        description: "Read a file".into(),
        schema: json!({"type":"object"}),
    };
    let authority = Authority::new(
        model.clone(),
        vec![ToolFingerprint {
            name: read.name.clone(),
            schema_hash: read.schema_hash().unwrap(),
            replay: ReplayPolicy::Unsafe,
        }],
        [0; 32],
    );
    let input = Message {
        role: Role::User,
        parts: vec![ContentPart::Text("Inspect".into())],
    };
    let start = apply(
        &mut journal,
        Event::Submit {
            key: None,
            input: input.clone(),
            authority,
            wall_ms: WallMs(1),
        },
    );
    let [Effect::CallModel { turn, attempt }] = start.effects[..] else {
        panic!("expected inference")
    };
    let head = journal.head().unwrap();
    let desired = ModelContext {
        source: ReplaySource {
            model,
            scope: None,
            api: None,
        },
        system: vec!["Inspect only".into()],
        tools: vec![read],
        disabled: vec![],
        nested: vec![],
        inline_tools: false,
        validated_tools: false,
        inline_settings: false,
        effort: None,
        max_output: 256,
    };
    let env = Timeline::default()
        .project(&head, &start.records, desired)
        .unwrap();
    let policy = ContextPolicy {
        context: &ContextConfig {
            max_input_bytes: 8192,
            reply_reserve_bytes: 512,
            keep_recent_turns: 1,
        },
        enabled: false,
        hints: false,
        context_window: None,
        input_tokens: None,
    };
    let (projection, prune) = env
        .project(
            &start.records,
            head.active.as_ref().unwrap(),
            &policy,
            Seq(0),
            None,
            &Hint::default(),
        )
        .unwrap();
    assert!(prune.is_none());
    assert_eq!(projection.req.messages, [input]);
    let sent = SentRequest::new(&projection.req, None);
    let call = |name: &str| ContentPart::ToolCall {
        id: name.into(),
        name: name.into(),
        args: json!({"path":"./a"}),
        replay: None,
    };
    let response = Response {
        parts: vec![call("edit"), call("read")],
        stop: StopReason::ToolUse,
        usage: None,
        response_id: Some("raw".into()),
    };
    let approvals = Rc::new(Cell::new(0));
    let mut future = pin!(sent.prepare(
        response,
        turn,
        false,
        |_| false,
        |call| {
            let approvals = approvals.clone();
            async move {
                assert_eq!(call.tool, "read");
                poll_fn(|cx| {
                    if approvals.replace(1) == 0 {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
                Ok(json!({"path":"a"}))
            }
        }
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert_eq!(journal.head().unwrap(), head);
    let Poll::Ready(Ok(model)) = future.as_mut().poll(&mut cx) else {
        panic!("preflight did not finish")
    };
    assert!(model.response.response_id.is_none());
    let applied = apply(
        &mut journal,
        model_event(WallMs(2), turn, attempt, Ok(model)),
    );
    assert!(applied.records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { tool, status: ToolStatus::Error, .. } if tool == "edit")));
    let [Effect::RunTools { calls, .. }] = applied.effects.as_slice() else {
        panic!("expected one batch")
    };
    let mut batch = Batch::new(
        calls.clone(),
        Admission::Approved,
        Room::remaining(policy.context, projection.estimated_bytes),
    );
    let Dispatch::Run(group) = batch.next_group(false, |_| None).unwrap() else {
        panic!("expected read")
    };
    assert!(!batch.has_calls());
    let Ok([(call, args)]) = <[_; 1]>::try_from(group.calls) else {
        panic!("expected one call")
    };
    assert_eq!(call.tool, "read");
    assert_eq!(args, json!({"path":"a"}));
    let event = batch.room.observe(
        call,
        Observation {
            status: ToolStatus::Ok,
            model_view: "contents".into(),
            images: vec![],
            compact: None,
            artifact: None,
        },
        WallMs(3),
    );
    let next = apply(&mut journal, event);
    assert!(matches!(
        next.effects.as_slice(),
        [Effect::CallModel { .. }]
    ));
    assert!(journal.reopen().all_records().unwrap().iter().any(|r| matches!(&r.entry, Entry::ToolResult {tool, model_view, ..} if tool == "read" && model_view == "contents")));
}
