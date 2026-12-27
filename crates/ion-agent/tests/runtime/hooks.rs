use std::sync::{Arc, Mutex};

use ion_agent::{
    Entry, Hook, HookDecision, HookFuture, HookPipeline, PreToolCall, Runtime, ScriptedProvider,
    Seq, Tool, ToolCatalog, ToolOutput, ToolSpec, ToolStatus, fn_tool,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;

use super::{call, calls, model, say};

#[tokio::test]
async fn steering_rebuilds_and_reauthorizes_before_first_dispatch() {
    struct Gate {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        checked: Mutex<Vec<Vec<ion_agent::Message>>>,
    }
    impl Hook for Gate {
        fn pre_model<'a>(&'a self, req: &'a ion_agent::Request) -> HookFuture<'a> {
            Box::pin(async move {
                self.checked.lock().unwrap().push(req.messages.clone());
                if req.messages.len() == 1 {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(())
            })
        }
    }
    let gate = Arc::new(Gate {
        entered: Default::default(),
        release: Default::default(),
        checked: Default::default(),
    });
    let provider = Arc::new(ScriptedProvider::new([say("done")]));
    let rt = Runtime::builder(provider.clone(), model())
        .hooks(HookPipeline::new(vec![gate.clone()]))
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("steer.db");
    let s = rt.open_new(&path).await.unwrap();
    let run = s.submit(super::input("start")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    s.steer(run.turn(), None, super::input("adjust"))
        .await
        .unwrap();
    let rev = s.revision().await.unwrap();
    let mut draft = s.queue_steer(run.turn(), super::input("queued"));
    assert_eq!(s.revision().await.unwrap(), rev);
    gate.release.notify_one();
    assert_eq!(run.wait().await.unwrap().text, "done");
    assert!(matches!(draft.try_result(), Some(Ok(()))));
    let expected = vec![
        super::input("start"),
        super::input("adjust"),
        super::input("queued"),
    ];
    assert_eq!(
        *gate.checked.lock().unwrap(),
        [vec![super::input("start")], expected.clone()]
    );
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(provider.requests()[0].messages, expected);
    let mut transcript = ion_session::Transcript::new();
    let records = s.page(Seq(0), 32).await.unwrap();
    let boundary = records
        .iter()
        .position(|r| matches!(r.entry, Entry::SteeringApplied { .. }))
        .unwrap();
    for rec in &records[..=boundary] {
        transcript.apply(rec);
    }
    assert_eq!(transcript.queued_steers().len(), 0);
    assert!(
        matches!(&transcript.items().last().unwrap().kind, ion_session::ItemKind::Steer(msg) if msg == &expected[2])
    );
    s.close().await.unwrap();
    rt.open_existing(path).await.unwrap().close().await.unwrap();
}

#[tokio::test]
async fn rejected_or_interrupted_preflight_cannot_publish_model_context() {
    struct Check(Arc<tokio::sync::Notify>);
    impl Hook for Check {
        fn pre_model<'a>(&'a self, req: &'a ion_agent::Request) -> HookFuture<'a> {
            Box::pin(async move {
                match req.effort {
                    None => Err(ion_agent::HookError("blocked".into())),
                    Some(ion_agent::Effort::Low) => {
                        self.0.notify_one();
                        std::future::pending().await
                    }
                    _ => Ok(()),
                }
            })
        }
    }
    let started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(ScriptedProvider::new([say("accepted")]));
    let rt = Runtime::builder(provider.clone(), model())
        .hooks(HookPipeline::new(vec![Arc::new(Check(started.clone()))]))
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let s = rt.open_new(dir.path().join("s.db")).await.unwrap();
    let history = s.history().unwrap();
    let denied = s.prompt("deny").await.unwrap();
    assert!(matches!(denied.outcome, ion_agent::TurnOutcome::Failed(_)));
    s.set_effort(Some(ion_agent::Effort::Low)).await.unwrap();
    s.submit(super::input("pause")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    s.interrupt().await.unwrap();
    assert!(history.head().unwrap().model_context.is_none());
    assert!(provider.requests().is_empty());
    s.set_effort(Some(ion_agent::Effort::High)).await.unwrap();
    assert_eq!(s.prompt("run").await.unwrap().text, "accepted");
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(
        history.head().unwrap().model_context.unwrap().effort,
        Some(ion_agent::Effort::High)
    );
    s.close().await.unwrap();
}

struct Gate {
    seen: Mutex<Vec<Value>>,
    deny: bool,
}

impl Hook for Gate {
    fn normalize_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, Option<Value>> {
        Box::pin(async move {
            let _ = call;
            Ok((!self.deny).then(|| json!({"n": 7})))
        })
    }

    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(call.args.clone());
            Ok(if self.deny {
                HookDecision::Deny("denied".into())
            } else {
                HookDecision::Allow
            })
        })
    }
}

#[derive(Deserialize)]
struct Args {
    n: usize,
}

fn spec(schema: Value) -> ToolSpec {
    ToolSpec {
        name: "typed".into(),
        description: String::new(),
        schema,
    }
}

#[tokio::test]
async fn contradictory_provider_batch_fails_before_any_tool_hook() {
    let gate = Arc::new(Gate {
        seen: Mutex::new(Vec::new()),
        deny: true,
    });
    let response = calls(vec![
        call("a", "typed", json!({"n":1})),
        ion_agent::ContentPart::ResponsesText {
            text: "No.".into(),
            refusal: true,
            replay: None,
        },
    ]);
    let tool = fn_tool(spec(json!({"type":"object"})), |_: Args, _| async {
        panic!("refused call executed")
    });
    let rt = Runtime::builder(ScriptedProvider::new([response]), model())
        .tools(vec![Arc::new(tool)])
        .hooks(HookPipeline::new(vec![gate.clone()]))
        .build()
        .unwrap();
    let dir = tempdir().unwrap();
    let s = rt.open_or_create(dir.path().join("test.db")).await.unwrap();
    let out = s.prompt("test").await.unwrap();
    assert!(matches!(out.outcome, ion_agent::TurnOutcome::Failed(msg) if msg.contains("refusal")));
    assert!(gate.seen.lock().unwrap().is_empty());
    let records = s.history().unwrap().page(Seq(0), 32).unwrap();
    assert!(!records.iter().any(|r| matches!(
        r.entry,
        Entry::ToolIntent { .. } | Entry::AssistantCommitted { .. }
    )));
    s.close().await.unwrap();
}

#[tokio::test]
async fn typed_tool_observes_final_args_and_hook_denial_is_ordered() {
    let gate = Arc::new(Gate {
        seen: Mutex::new(Vec::new()),
        deny: false,
    });
    let deny = Arc::new(Gate {
        seen: Mutex::new(Vec::new()),
        deny: true,
    });
    let after = Arc::new(Gate {
        seen: Mutex::new(Vec::new()),
        deny: true,
    });
    let tool: Arc<dyn Tool> = Arc::new(fn_tool(
        spec(json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]})),
        |a: Args, _| async move {
            Ok(ToolOutput {
                model_view: a.n.to_string(),
                ..ToolOutput::default()
            })
        },
    ));
    let dir = tempdir().unwrap();
    for (i, hooks) in [
        vec![gate.clone() as Arc<dyn Hook>],
        vec![gate.clone() as Arc<dyn Hook>, deny.clone(), after.clone()],
    ]
    .into_iter()
    .enumerate()
    {
        let rt = Runtime::builder(
            ScriptedProvider::new([calls(vec![call("a", "typed", json!({"n":1}))]), say("ok")]),
            model(),
        )
        .tools(vec![tool.clone()])
        .hooks(HookPipeline::new(hooks))
        .build()
        .unwrap();
        let s = rt
            .open_or_create(dir.path().join(format!("{i}.db")))
            .await
            .unwrap();
        s.prompt("test").await.unwrap();
        let recs = s.history().unwrap().page(Seq(0), 32).unwrap();
        let events: Vec<_> = recs
            .iter()
            .filter_map(|rec| match &rec.entry {
                Entry::ToolIntent { args, .. } => Some(args.clone()),
                _ => None,
            })
            .collect();
        if i == 0 {
            assert_eq!(events, [json!({"n":7})]);
            assert!(recs.iter().any(|rec| matches!(&rec.entry, Entry::ToolResult { model_view, status: ToolStatus::Ok, .. } if model_view == "7")));
        } else {
            assert!(events.is_empty());
            assert!(recs.iter().any(|rec| matches!(&rec.entry, Entry::ToolResult { model_view, status: ToolStatus::Error, .. } if model_view == "denied")));
        }
        s.close().await.unwrap();
    }
    assert_eq!(*gate.seen.lock().unwrap(), [json!({"n":7}), json!({"n":7})]);
    assert_eq!(*deny.seen.lock().unwrap(), [json!({"n":7})]);
    assert!(after.seen.lock().unwrap().is_empty());
}

#[test]
fn schema_diagnostics_exclude_argument_values_and_fingerprints_are_canonical() {
    let schema = json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"]});
    let make = |schema| -> Arc<dyn Tool> {
        Arc::new(fn_tool(spec(schema), |_: Args, _| async {
            Ok(ToolOutput::default())
        }))
    };
    let a = ToolCatalog::new([make(schema.clone())]).unwrap();
    let b = ToolCatalog::new([make(
        json!({"required":["n"],"properties":{"n":{"type":"integer"}},"type":"object"}),
    )])
    .unwrap();
    assert_eq!(a.authority(model()), b.authority(model()));
    assert!(ToolCatalog::new([make(schema.clone()), make(schema)]).is_err());
    let err = a
        .validate("typed", &json!({"n":"value to keep private"}))
        .unwrap_err()
        .to_string();
    assert!(err.contains("/n") && err.to_lowercase().contains("integer"));
    assert!(!err.contains("value to keep private"));
}

#[tokio::test]
async fn denied_idempotent_call_has_no_intent_to_replay_after_loss() {
    use ion_agent::{ExecutionId, ReplayPolicy, TurnOutcome};
    use ion_session::{Event, Journal, SessionId, SqliteJournal, TurnMachine, WallMs};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Deny;
    impl Hook for Deny {
        fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
            Box::pin(async move {
                Ok(if call.tool == "typed" {
                    HookDecision::Deny("denied".into())
                } else {
                    HookDecision::Allow
                })
            })
        }
    }

    let dir = tempdir().unwrap();
    let path = dir.path().join("session.db");
    let count = Arc::new(AtomicUsize::new(0));
    let lost_count = Arc::new(AtomicUsize::new(0));
    let denied: Arc<dyn Tool> = Arc::new(
        fn_tool(spec(json!({"type":"object"})), {
            let count = count.clone();
            move |_: Value, _| {
                count.fetch_add(1, Ordering::Relaxed);
                async { Ok(ToolOutput::default()) }
            }
        })
        .with_replay(ReplayPolicy::Idempotent),
    );
    let lost: Arc<dyn Tool> = Arc::new(fn_tool(
        ToolSpec {
            name: "lost".into(),
            ..spec(json!({"type":"object"}))
        },
        {
            let lost_count = lost_count.clone();
            move |_: Value, _| {
                lost_count.fetch_add(1, Ordering::Relaxed);
                async { Ok(ToolOutput::default()) }
            }
        },
    ));
    let tools = vec![lost, denied];
    let hooks = || HookPipeline::new(vec![Arc::new(Deny) as Arc<dyn Hook>]);

    // Phase 1: a hook-denied call is observed as an error without ever
    // creating a tool intent, so nothing about it can be replayed later.
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("b", "typed", json!({}))]), say("done")]),
        model(),
    )
    .tools(tools.clone())
    .hooks(hooks())
    .build()
    .unwrap();
    let s = rt.open_or_create(&path).await.unwrap();
    let turn = s.submit(super::input("run")).await.unwrap().turn();
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Completed);
    let records = s.history().unwrap().page(Seq(0), 32).unwrap();
    assert!(records.iter().any(|rec| matches!(&rec.entry,
        Entry::ToolResult {call_id, status: ToolStatus::Error, model_view, ..}
        if call_id == "b" && model_view == "denied"
    )));
    assert!(!records.iter().any(|rec| matches!(&rec.entry,
        Entry::ToolIntent {call_id, ..} if call_id == "b"
    )));
    assert_eq!(count.load(Ordering::Relaxed), 0);
    s.close().await.unwrap();
    drop(rt);

    // Phase 2: the owner dies after committing an intent for another call.
    // Recovery resolves that intent as Unknown without replaying anything.
    {
        let loss_path = dir.path().join("loss.db");
        let mut db = SqliteJournal::open_new(&loss_path, SessionId("loss".into())).unwrap();
        let rt2 = Runtime::builder(ScriptedProvider::new([say("Recovered.")]), model())
            .tools(tools.clone())
            .hooks(hooks())
            .build()
            .unwrap();
        let start = TurnMachine::step(
            &db.head().unwrap(),
            None,
            Event::Submit {
                key: None,
                input: super::input("run once"),
                authority: rt2.profile().authority(),
                wall_ms: WallMs(1),
            },
        )
        .unwrap();
        db.commit(start.into_plan().unwrap()).unwrap();
        let t = db.head().unwrap().active.unwrap();
        let ev = Event::ModelDone {
            turn: t.turn,
            attempt: t.in_flight_attempt.unwrap(),
            rejected: Vec::new(),
            wall_ms: WallMs(2),
            resp: calls(vec![call("a", "lost", json!({}))]),
        };
        let step = TurnMachine::step(&db.head().unwrap(), None, ev).unwrap();
        db.commit(step.into_plan().unwrap()).unwrap();
        tools[0]
            .execute(
                json!({}),
                ion_agent::ToolContext::new(dir.path().into(), Default::default(), 1024),
            )
            .await
            .unwrap();
        assert_eq!(lost_count.load(Ordering::Relaxed), 1);
        drop(db);

        let s = rt2.open_existing(&loss_path).await.unwrap();
        let h = s.history().unwrap();
        let cut = h.unfinished_turn().unwrap().unwrap();
        assert_eq!(cut.pending_intents.len(), 1);
        assert_eq!(cut.pending_intents.values().next().unwrap().call_id, "a");
        assert_eq!(
            s.resume(
                ExecutionId {
                    session_id: s.id().clone(),
                    turn: t.turn,
                    generation: cut.generation,
                },
                Default::default()
            )
            .await
            .unwrap()
            .map(|run| run.turn()),
            Some(t.turn)
        );
        assert_eq!(
            s.wait(t.turn).await.unwrap().outcome,
            TurnOutcome::Completed
        );
        assert_eq!(count.load(Ordering::Relaxed), 0);
        assert_eq!(lost_count.load(Ordering::Relaxed), 1);
        s.close().await.unwrap();
    }
}

struct Reentrant {
    session: Mutex<std::sync::Weak<ion_agent::SessionClient>>,
}

impl Hook for Reentrant {
    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        let s = self.session.lock().unwrap().upgrade().unwrap();
        Box::pin(async move {
            s.steer(call.turn, None, super::input("from preflight"))
                .await
                .unwrap();
            Ok(HookDecision::Allow)
        })
    }

    fn on_stop(&self, turn: ion_agent::TurnId) -> HookFuture<'_> {
        let s = self.session.lock().unwrap().upgrade().unwrap();
        Box::pin(async move {
            let _observer = s.observe();
            assert!(matches!(
                s.steer(turn, None, super::input("from stop")).await,
                Err(ion_agent::RuntimeError::Machine(_))
            ));
            Err(ion_agent::HookError("stop warning".into()))
        })
    }
}

#[tokio::test]
async fn hooks_can_steer_and_interrupt_reports_stop_warning() {
    use ion_agent::{EventStream, StreamEvent, TurnOutcome};
    use std::time::Duration;
    use tokio::sync::Notify;

    let hook = Arc::new(Reentrant {
        session: Mutex::default(),
    });
    let started = Arc::new(Notify::new());
    let stream = futures_util::stream::once({
        let started = started.clone();
        async move {
            started.notify_one();
            std::future::pending().await
        }
    });
    let first = calls(vec![call("a", "typed", json!({}))]);
    let provider = Arc::new(ScriptedProvider::from_streams([
        Ok(Box::pin(futures_util::stream::iter([Ok(StreamEvent::Done(first))])) as EventStream),
        Ok(Box::pin(stream) as EventStream),
    ]));
    let tool = fn_tool(spec(json!({"type":"object"})), |_: Value, _| async {
        Ok(ToolOutput::default())
    });
    let rt = Runtime::builder(provider.clone(), model())
        .tools(vec![Arc::new(tool)])
        .hooks(HookPipeline::new(vec![hook.clone()]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    *hook.session.lock().unwrap() = Arc::downgrade(&s.client());
    let run = s.submit(super::input("run")).await.unwrap();
    let turn = run.turn();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    assert!(
        provider.requests()[1]
            .messages
            .contains(&super::input("from preflight"))
    );
    let report = tokio::time::timeout(Duration::from_secs(5), s.interrupt())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.cleanup_errors, ["stop warning"]);
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    assert!(matches!(s.wait_task(turn).await,
        Err(ion_agent::RuntimeError::Tool(ion_agent::ToolError::Cleanup(msg))) if msg == "stop warning"
    ));
    let next = s.submit(super::input("next")).await.unwrap();
    assert!(!run.request_stop().await.unwrap());
    next.wait().await.unwrap();
    assert_eq!(s.close().await.unwrap().cleanup_errors, ["stop warning"]);
    assert!(matches!(run.wait().await,
        Err(ion_agent::RuntimeError::Tool(ion_agent::ToolError::Cleanup(msg))) if msg == "stop warning"
    ));
}

#[tokio::test]
async fn concurrent_interrupts_join_one_stop_and_cannot_spill_into_the_next_turn() {
    use ion_agent::{EventStream, HookError, TurnId, TurnOutcome};

    struct Warn;
    impl Hook for Warn {
        fn on_stop(&self, turn: TurnId) -> HookFuture<'_> {
            Box::pin(async move { Err(HookError(format!("stop {}", turn.0))) })
        }
    }
    let provider = ScriptedProvider::from_streams(
        (0..2).map(|_| Ok(Box::pin(futures_util::stream::pending()) as EventStream)),
    );
    let s = Runtime::builder(provider, model())
        .hooks(HookPipeline::new(vec![Arc::new(Warn)]))
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();

    let first = s.submit(super::input("one")).await.unwrap().turn();
    // Poll more callers than the control queue can hold, without yielding
    // to the actor. Abandon the initiating waiter and delay the rest.
    let clients = [s.client(), s.client()];
    let mut stops: Vec<_> = (0..128)
        .map(|i| Box::pin(clients[i % 2].interrupt()))
        .collect();
    for stop in &mut stops {
        assert!(futures_util::poll!(stop).is_pending());
    }
    drop(stops.remove(0));
    let report = stops.remove(0).await.unwrap();
    assert_eq!(report.cleanup_errors, [format!("stop {}", first.0)]);
    let second = s.submit(super::input("two")).await.unwrap().turn();
    // A delayed send here would stop turn two.
    for stop in stops {
        assert_eq!(stop.await.unwrap(), report);
    }
    assert_eq!(s.wait(first).await.unwrap().outcome, TurnOutcome::Stopped);
    let report = s.interrupt().await.unwrap();
    assert_eq!(report.cleanup_errors, [format!("stop {}", second.0)]);
    assert!(s.interrupt().await.unwrap().cleanup_errors.is_empty());
    let client = s.client();
    let mut idle = Box::pin(client.interrupt());
    assert!(futures_util::poll!(&mut idle).is_pending());
    s.request_close(ion_agent::CloseMode::StopAndJoin);
    assert_eq!(s.close().await.unwrap().cleanup_errors.len(), 2);
    assert!(idle.await.unwrap().cleanup_errors.is_empty());
}

#[tokio::test]
async fn stop_hook_timeout_is_reported_on_interrupt() {
    use ion_agent::EventStream;
    use std::{future::pending, time::Duration};

    struct Stalled;
    impl Hook for Stalled {
        fn on_stop(&self, _: ion_agent::TurnId) -> HookFuture<'_> {
            Box::pin(pending())
        }
    }

    let provider = ScriptedProvider::from_streams([Ok(
        Box::pin(futures_util::stream::pending()) as EventStream
    )]);
    let rt = Runtime::builder(provider, model())
        .hooks(HookPipeline::new(vec![Arc::new(Stalled)]))
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.submit(super::input("run")).await.unwrap();
    let report = tokio::time::timeout(Duration::from_secs(5), s.interrupt())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.cleanup_errors, ["stop hook timed out"]);
    assert_eq!(
        s.close().await.unwrap().cleanup_errors,
        report.cleanup_errors
    );
}
