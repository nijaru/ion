use std::{sync::Arc, time::Duration};

use ion_agent::{
    Entry, ExecutionId, Hook, HookFuture, HookPipeline, ModelProvider, PreToolCall, Request,
    Runtime, ScriptedProvider, Seq, StreamFuture, ToolOutput, ToolSpec, TurnId, TurnOutcome,
    fn_tool,
};
use ion_session::{
    Event, Journal, OperatorCall, SessionId, SqliteHistory, SqliteJournal, ToolStatus, TurnMachine,
    WallMs,
};
use serde_json::{Value, json};
use tokio::{sync::Notify, time::timeout};

use super::{model, say};

fn spec() -> ToolSpec {
    ToolSpec {
        name: "fixture".into(),
        description: String::new(),
        schema: json!({"type":"object"}),
    }
}

fn call() -> OperatorCall {
    OperatorCall {
        tool: "fixture".into(),
        args: json!({"original": true}),
        include_in_context: false,
    }
}

struct Offline;
impl ModelProvider for Offline {
    fn available(&self) -> bool {
        false
    }
    fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
        panic!("no provider request expected")
    }
}

#[tokio::test]
async fn detached_history_and_reopen_recover_a_lost_operator_without_execution_authority() {
    for include_in_context in [false, true] {
        recover_lost_operator(include_in_context).await;
    }
}

async fn recover_lost_operator(include_in_context: bool) {
    let script = Arc::new(ScriptedProvider::new([say("checked")]));
    let approved = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(fn_tool(spec(), |_: Value, _| async {
            panic!("do not launch fixture")
        }))])
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator.db");
    let session_id = SessionId("fixture".into());
    let mut j = SqliteJournal::open_new(&path, session_id.clone()).unwrap();
    let step = TurnMachine::step(
        &j.head().unwrap(),
        None,
        Event::Operator {
            call: OperatorCall {
                include_in_context,
                ..call()
            },
            authority: approved.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    j.commit(step.into_plan().unwrap()).unwrap();
    drop(j);
    let h = SqliteHistory::open(&path).unwrap();
    let rev = h.rev().unwrap();
    assert!(h.unfinished_turn().unwrap().unwrap().is_operator());

    let offline = Runtime::builder(Offline, model()).build().unwrap();
    let expected = h.reopen_state().unwrap().identity();
    assert_eq!(expected.cut, ion_session::sqlite::ReopenCut::Operator);
    let mut different = expected.clone();
    different.cut = ion_session::sqlite::ReopenCut::Model;
    assert!(matches!(
        offline.open_expected(&path, &different).await,
        Err(ion_agent::RuntimeError::SessionChanged)
    ));
    // Rejection must release the writer without settling the interrupted call.
    let s = offline.open_expected(&path, &expected).await.unwrap();
    let status = s.status_detail().await.unwrap();
    assert!(status.operator());
    let proof = status.recovery().unwrap();
    assert_eq!(
        proof,
        ExecutionId {
            session_id,
            turn: TurnId(1),
            generation: 1,
        }
    );
    assert_eq!(h.rev().unwrap(), rev);
    let run = s.resume(proof, Default::default()).await.unwrap().unwrap();
    let end = run.wait().await.unwrap();
    assert_eq!(end.outcome, TurnOutcome::Completed);
    assert_eq!(end.operator_status, Some(ToolStatus::Unknown));
    assert!(!end.succeeded());
    assert!(h.unfinished_turn().unwrap().is_none());
    assert!(h.page(rev, 16).unwrap().iter().any(|r| matches!(
        r.entry,
        Entry::ToolResult {
            status: ToolStatus::Unknown,
            ..
        }
    )));
    s.close().await.unwrap();

    let s = approved.open_existing(&path).await.unwrap();
    assert_eq!(s.wait(end.turn).await.unwrap(), end);
    s.prompt("continue").await.unwrap();
    let requests = script.requests();
    let text = requests[0].messages[0].parts[0].text().unwrap();
    if include_in_context {
        assert!(text.contains("verify before retrying"), "{text}");
    } else {
        assert_eq!(requests[0].messages.len(), 1);
        assert_eq!(text, "continue");
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn memory_artifact_eviction_is_distinct_from_end_of_capture() {
    let tool = fn_tool(spec(), |args: Value, _| async move {
        Ok(ToolOutput {
            raw: Some(vec![
                args["byte"].as_u64().unwrap() as u8;
                ion_session::MemJournal::ARTIFACT_LIMIT
            ]),
            ..Default::default()
        })
    });
    let s = Runtime::builder(ScriptedProvider::default(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    // Cross the 32 MiB retention budget with individually complete captures.
    for byte in 0..17 {
        let turn = s
            .run_tool(OperatorCall {
                args: json!({"byte":byte}),
                ..call()
            })
            .await
            .unwrap()
            .turn();
        s.wait(turn).await.unwrap();
    }
    let spans: Vec<_> = s
        .page(Seq(0), 256)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|r| match r.entry {
            Entry::ToolResult {
                artifact: Some(span),
                ..
            } => Some(span),
            _ => None,
        })
        .collect();
    assert_eq!(spans.len(), 17);
    assert!(spans.iter().all(|span| span.complete));
    let last = spans.last().unwrap();
    assert_eq!(
        s.artifact_slice(last.id.clone(), last.bytes - 3, 8)
            .await
            .unwrap(),
        [16; 3]
    );
    assert!(
        s.artifact_slice(last.id.clone(), last.bytes, 8)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(s.artifact_slice(spans[0].id.clone(), 0, 8).await,
        Err(ion_agent::RuntimeError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound && e.to_string().contains("evicted")));
    s.close().await.unwrap();
}

#[tokio::test]
async fn only_an_operator_failure_invalidates_dependents_not_a_repaired_tool_error() {
    let gate = Arc::new(Notify::new());
    let tool = fn_tool(spec(), {
        let gate = gate.clone();
        move |_: Value, _| {
            let gate = gate.clone();
            async move {
                gate.notified().await;
                Err(ion_agent::ToolError::Failed("failed".into()))
            }
        }
    });
    let script = Arc::new(ScriptedProvider::new([
        super::calls(vec![super::call("a", "fixture", json!({}))]),
        say("repaired"),
        say("next"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let operator = s.run_tool(call()).await.unwrap();
    let dependent = s.follow_up(super::input("do not send"));
    gate.notify_one();
    let end = operator.wait().await.unwrap();
    assert_eq!(end.operator_status, Some(ToolStatus::Error));
    assert!(!end.succeeded());
    assert!(matches!(
        dependent.await,
        Err(ion_agent::RuntimeError::AdmissionCancelled)
    ));
    let repair = s.submit(super::input("repair")).await.unwrap();
    let next = s.follow_up(super::input("next task"));
    gate.notify_one();
    assert!(repair.wait().await.unwrap().succeeded());
    assert_eq!(next.await.unwrap().wait().await.unwrap().text, "next");
    assert_eq!(script.requests().len(), 3);
    assert_eq!(s.wait(end.turn).await.unwrap(), end);
    s.close().await.unwrap();
}

#[tokio::test]
async fn operator_wait_does_not_return_the_previous_turn() {
    let gate = Arc::new(Notify::new());
    let tool = fn_tool(spec(), {
        let gate = gate.clone();
        move |_: Value, _| {
            let gate = gate.clone();
            async move {
                gate.notified().await;
                Ok(ToolOutput::default())
            }
        }
    });
    let script = Arc::new(ScriptedProvider::new([say("first")]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(tool)])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert_eq!(s.prompt("first").await.unwrap().turn, TurnId(1));
    let turn = s.run_tool(call()).await.unwrap().turn();
    assert!(
        timeout(Duration::from_millis(25), s.wait(turn))
            .await
            .is_err()
    );
    gate.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(5), s.wait(turn))
            .await
            .unwrap()
            .unwrap()
            .turn,
        TurnId(2)
    );
    assert_eq!(script.requests().len(), 1);
    s.close().await.unwrap();
}

#[tokio::test]
async fn stopping_during_operator_authorization_records_no_execution() {
    struct Pause(Notify);
    impl Hook for Pause {
        fn pre_tool<'a>(&'a self, _: &'a PreToolCall) -> HookFuture<'a, ion_agent::HookDecision> {
            self.0.notify_one();
            Box::pin(std::future::pending())
        }
    }
    let gate = Arc::new(Pause(Notify::new()));
    let tool = fn_tool(spec(), |_: Value, _| async { panic!("never approved") });
    let rt = Runtime::builder(Offline, model())
        .tools(vec![Arc::new(tool)])
        .hooks(HookPipeline::new(vec![gate.clone()]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.run_tool(call()).await.unwrap().turn();
    timeout(Duration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    s.interrupt().await.unwrap();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    assert!(s.page(Seq(0), 16).await.unwrap().iter().any(|r| matches!(
        r.entry,
        Entry::ToolResult {
            status: ToolStatus::Skipped,
            ..
        }
    )));
    s.close().await.unwrap();
}

struct Rewrite;
impl Hook for Rewrite {
    fn normalize_tool<'a>(&'a self, _: &'a PreToolCall) -> HookFuture<'a, Option<Value>> {
        Box::pin(async { Ok(Some(json!({"different": true}))) })
    }
}

#[tokio::test]
async fn operator_never_executes_arguments_changed_after_admission() {
    let tool = fn_tool(spec(), |_: Value, _| async {
        panic!("changed arguments must not execute")
    });
    let rt = Runtime::builder(Offline, model())
        .tools(vec![Arc::new(tool)])
        .hooks(HookPipeline::new(vec![Arc::new(Rewrite)]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let turn = s.run_tool(call()).await.unwrap().turn();
    s.wait(turn).await.unwrap();
    let records = s.page(Seq(0), 16).await.unwrap();
    assert!(
        records
            .iter()
            .any(|r| matches!(&r.entry, Entry::ToolIntent { args, .. } if *args == call().args))
    );
    assert!(records.iter().any(|r| matches!(&r.entry, Entry::ToolResult { status: ToolStatus::Error, model_view, .. } if model_view.contains("would change"))));
    s.close().await.unwrap();
}
