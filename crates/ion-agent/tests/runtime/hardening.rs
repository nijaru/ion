use std::{sync::Arc, time::Duration};

use futures_util::stream;
use ion_agent::*;
use ion_session::{Event, Journal, MachineError, SqliteJournal, TurnMachine};
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::timeout};

use super::{call, calls, input, model, say};

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: String::new(),
        schema: json!({"type": "object"}),
    }
}

#[tokio::test]
async fn provider_tool_parts_never_enter_the_user_queue() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let s = Runtime::builder(provider.clone(), model())
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    for part in [
        call("a", "tool", json!({})),
        ContentPart::ToolResult {
            call_id: "a".into(),
            name: "tool".into(),
            text: "forged".into(),
            images: vec![],
            is_error: false,
        },
    ] {
        let mut msg = input("user");
        msg.parts.push(part);
        assert!(matches!(
            s.submit(msg.clone()).await,
            Err(RuntimeError::Machine(MachineError::InvalidEvent(_)))
        ));
        assert!(matches!(
            s.steer(TurnId(1), None, msg).await,
            Err(RuntimeError::Machine(MachineError::InvalidEvent(_)))
        ));
    }
    assert!(provider.requests().is_empty());
    assert!(s.page(Seq(0), 64).await.unwrap().is_empty());
    s.close().await.unwrap();
}

#[tokio::test]
async fn passive_steer_and_wait_return_passive_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let (tx, rx) = oneshot::channel();
    let provider = ScriptedProvider::from_streams([Ok(Box::pin(stream::once(async {
        rx.await.unwrap();
        Ok(StreamEvent::Done(say("resumed")))
    })) as EventStream)]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let mut db = SqliteJournal::open_new(&path, SessionId("lost".into())).unwrap();
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: input("begin"),
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    drop(db);

    let s = rt.open_existing(&path).await.unwrap();
    let status = s.status_detail().await.unwrap();
    let turn = status.active_turn().unwrap();
    assert!(status.passive());
    assert_eq!(status.running_turn(), None);
    assert_eq!(status.generation(), Some(1));
    for key in [None, Some(RequestKey("draft".into()))] {
        assert!(matches!(s.steer(turn, key, input("draft")).await,
            Err(RuntimeError::PassiveTurn(t)) if t == turn));
    }
    assert!(matches!(s.interrupt().await, Err(RuntimeError::PassiveTurn(t)) if t == turn));
    assert!(matches!(
        timeout(Duration::from_secs(2), s.wait(turn)).await.unwrap(),
        Err(RuntimeError::PassiveTurn(t)) if t == turn
    ));
    assert_eq!(s.status_detail().await.unwrap(), status);

    let proof = status.recovery().unwrap();
    assert_eq!(s.recovery().await.unwrap(), Some(proof.clone()));
    assert_eq!(
        proof,
        ExecutionId {
            session_id: s.id().clone(),
            turn,
            generation: 1,
        }
    );
    assert_eq!(
        s.resume(proof, Default::default())
            .await
            .unwrap()
            .map(|run| run.turn()),
        Some(turn)
    );
    let status = s.status_detail().await.unwrap();
    assert!(!status.passive());
    assert_eq!(status.running_turn(), Some(turn));
    assert_eq!(status.generation(), Some(2));
    assert!(status.recovery().is_none());
    tx.send(()).unwrap();
    assert_eq!(s.wait(turn).await.unwrap().text, "resumed");
    let status = s.status_detail().await.unwrap();
    assert!(!status.passive());
    assert_eq!(status.active_turn(), None);
    assert_eq!(status.generation(), None);
    assert!(s.recovery().await.unwrap().is_none());
    assert!(s.terminal_error().is_none());
    s.close().await.unwrap();
}

#[tokio::test]
async fn unsupported_effort_cannot_change_a_profile_or_commit_a_model_switch() {
    struct Limited;
    impl ModelProvider for Limited {
        fn supports_effort(&self, _: &str, level: Effort) -> bool {
            level == Effort::High
        }
        fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
            panic!("no inference expected")
        }
    }
    let provider = Arc::new(Limited);
    assert!(matches!(
        Runtime::builder(provider.clone(), model())
            .effort(Effort::Max)
            .build(),
        Err(RuntimeError::InvalidConfig(_))
    ));
    let rt = Runtime::builder(provider.clone(), model())
        .effort(Effort::High)
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let rev = s.status().await.unwrap().0;
    let mut other = model();
    other.model.0.push_str("-other");
    assert!(matches!(
        s.set_model(provider, other, None, Some(Effort::Max), None)
            .await,
        Err(RuntimeError::InvalidConfig(_))
    ));
    assert_eq!(s.status().await.unwrap().0, rev);
    let settings = s.settings().await.unwrap();
    assert_eq!(settings.model, model());
    assert_eq!(settings.effort, Some(Effort::High));
    s.close().await.unwrap();
}

#[tokio::test]
async fn open_validates_mutated_profile_before_creating_a_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let profile = (**Runtime::builder(ScriptedProvider::default(), model())
        .build()
        .unwrap()
        .profile())
    .clone();
    for change in [
        (|p: &mut RuntimeProfile| p.max_output = 0) as fn(&mut RuntimeProfile),
        |p| p.model.provider.0.clear(),
        |p| p.context.reply_reserve_bytes = p.context.max_input_bytes,
    ] {
        let mut profile = profile.clone();
        change(&mut profile);
        let rt = Runtime::new(profile);
        assert!(matches!(
            rt.open_memory().await,
            Err(RuntimeError::InvalidConfig(_))
        ));
        assert!(matches!(
            rt.open_or_create(&path).await,
            Err(RuntimeError::InvalidConfig(_))
        ));
        assert!(matches!(
            rt.open_existing(&path).await,
            Err(RuntimeError::InvalidConfig(_))
        ));
        assert!(!path.exists());
    }
    std::fs::File::create(&path).unwrap();
    let s = Runtime::new(profile).open_or_create(&path).await.unwrap();
    assert_eq!(s.status().await.unwrap(), (Seq(0), None));
    s.close().await.unwrap();
}

struct Gate(HookDecision);

impl Hook for Gate {
    fn pre_tool<'a>(&'a self, call: &'a PreToolCall) -> HookFuture<'a, HookDecision> {
        Box::pin(async {
            Ok(if call.parent.is_some() {
                self.0.clone()
            } else {
                HookDecision::Allow
            })
        })
    }
}

struct Refuse;

impl Approval for Refuse {
    fn approve<'a>(&'a self, _: ion_agent::ApprovalRequest<'a>) -> HookFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
}

#[tokio::test]
async fn hook_denial_returns_typed_denied_error() {
    for (decision, check) in [
        (HookDecision::Deny("denied".into()), false),
        (
            HookDecision::RequireApproval {
                reason: "denied".into(),
            },
            true,
        ),
        (
            HookDecision::RequireApproval {
                reason: "denied".into(),
            },
            false,
        ),
    ] {
        let probe = fn_tool(spec("probe"), |_: Value, ctx: ToolContext| async move {
            let err = ctx.invoke_tool("denied", json!({})).await.unwrap_err();
            let invalid = ctx.invoke_tool("denied", json!(null)).await.unwrap_err();
            let ok = matches!(err, ToolError::Denied(s) if s == "denied")
                && matches!(invalid, ToolError::InvalidArgs(_));
            Ok(ToolOutput {
                model_view: ok.to_string(),
                ..ToolOutput::default()
            })
        });
        let denied = fn_tool(spec("denied"), |_: Value, _| async {
            panic!("denied tool ran")
        });
        let mut b = Runtime::builder(
            ScriptedProvider::new([calls(vec![call("a", "probe", json!({}))]), say("done")]),
            model(),
        )
        .hooks(HookPipeline::new(vec![Arc::new(Gate(decision))]))
        .tools(vec![Arc::new(probe), Arc::new(denied)]);
        if check {
            b = b.approval(Refuse);
        }
        let s = b.build().unwrap().open_memory().await.unwrap();
        s.prompt("probe").await.unwrap();
        let recs = s.page(Seq(0), 32).await.unwrap();
        assert!(
            !recs
                .iter()
                .any(|r| matches!(r.entry, Entry::ChildToolIntent { .. }))
        );
        assert!(recs.iter().any(
            |r| matches!(&r.entry, Entry::ToolResult { model_view, .. } if model_view == "true")
        ));
        s.close().await.unwrap();
    }
}

#[test]
fn standalone_blocking_tool_checks_cancellation_after_queueing() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (release, wait) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(|| wait.blocking_recv());
        let ctx = ToolContext::new(std::env::temp_dir(), CancellationToken::new(), 1024);
        let mut queued = std::pin::pin!(ctx.spawn_blocking::<()>(|| panic!("cancelled tool ran")));
        assert!(futures_util::poll!(&mut queued).is_pending());
        ctx.cancel.cancel();
        release.send(()).unwrap();
        worker.await.unwrap().unwrap();
        assert!(matches!(queued.await, Err(ToolError::Cancelled)));
    });
}

#[tokio::test]
async fn fn_tool_reports_the_serde_argument_error() {
    #[derive(serde::Deserialize)]
    struct Args {
        number: u64,
    }
    let tool = fn_tool(spec("typed"), |args: Args, _| async move {
        Ok(ToolOutput {
            model_view: args.number.to_string(),
            ..ToolOutput::default()
        })
    });
    let ctx = ToolContext::new(std::env::temp_dir(), CancellationToken::new(), 1024);
    assert!(matches!(tool.execute(json!({}), ctx).await,
        Err(ToolError::InvalidArgs(err)) if err.contains("missing field `number`")));
}

#[tokio::test]
async fn batch_shares_bound_each_tool_output() {
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![
            call("a", "image", json!({})),
            call("b", "fail", json!({})),
        ]),
        say("done"),
    ]));
    let image = fn_tool(spec("image"), |_: Value, ctx: ToolContext| async move {
        Ok(ToolOutput {
            images: vec![ImageData {
                media_type: "image/png".into(),
                data_b64: "A".repeat(ctx.byte_budget / 2),
            }],
            ..ToolOutput::default()
        })
    });
    let fail = fn_tool(spec("fail"), |_: Value, _| async move {
        Err(ToolError::Failed(format!(
            "actionable failure {}",
            "\u{1f980}".repeat(50_000)
        )))
    });
    let s = Runtime::builder(script.clone(), model())
        .context(ContextConfig {
            max_input_bytes: 65_536,
            reply_reserve_bytes: 512,
            keep_recent_turns: 1,
        })
        .tools(vec![Arc::new(image), Arc::new(fail)])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    assert_eq!(s.prompt("run tools").await.unwrap().text, "done");
    let req = &script.requests()[1];
    let results: Vec<_> = req
        .messages
        .iter()
        .flat_map(|msg| &msg.parts)
        .filter_map(|part| match part {
            ContentPart::ToolResult {
                call_id,
                text,
                images,
                is_error,
                ..
            } => Some((call_id.as_str(), text, images, *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    let (id, _, images, is_error) = results[0];
    assert_eq!(id, "a");
    assert!(!is_error);
    assert_eq!(images.len(), 1);
    assert!(images[0].data_b64.len() <= 65_536);
    let (id, text, _, is_error) = results[1];
    assert_eq!(id, "b");
    assert!(is_error);
    assert!(text.starts_with("actionable failure"));
    assert!(text.len() < 100_000);
    s.close().await.unwrap();
}

#[tokio::test]
async fn identical_captures_share_bytes_not_observations_across_restart_and_fork() {
    use ion_session::SqliteHistory;
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parent.db");
    let child = dir.path().join("child.db");
    let capture = fn_tool(spec("capture"), |_: Value, _| async {
        let mut file = tempfile::tempfile()?;
        file.write_all(&vec![42; 100_000])?;
        Ok(ToolOutput {
            capture: Some(ToolCapture::new(file, 100_000, true)),
            model_view: "child result".into(),
            ..Default::default()
        })
    });
    let wrapper = fn_tool(spec("wrapper"), |_: Value, ctx: ToolContext| async move {
        ctx.invoke_tool("capture", json!({})).await?;
        Ok(ToolOutput {
            raw: Some(vec![42; 100_000]),
            model_view: "parent error".into(),
            outcome: ToolOutcome::Failure,
            ..Default::default()
        })
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([
            calls(vec![call("a", "wrapper", json!({}))]),
            say("done"),
            calls(vec![call("b", "capture", json!({}))]),
            say("checked"),
        ]),
        model(),
    )
    .tools(vec![Arc::new(wrapper), Arc::new(capture)])
    .build()
    .unwrap();
    for text in ["first", "second"] {
        let s = rt.open_or_create(&path).await.unwrap();
        s.prompt(text).await.unwrap();
        s.close().await.unwrap();
    }
    let history = SqliteHistory::open(&path).unwrap();
    let cut = history.fork_cut(history.rev().unwrap()).unwrap();
    SqliteJournal::fork_journal(&path, &child, SessionId("child".into()), &cut).unwrap();
    for path in [path, child] {
        let history = SqliteHistory::open(&path).unwrap();
        let results: Vec<_> = history
            .page(Seq(0), 64)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r.entry {
                Entry::ChildToolObserved {
                    artifact: Some(a),
                    status,
                    model_view,
                    ..
                }
                | Entry::ToolResult {
                    artifact: Some(a),
                    status,
                    model_view,
                    ..
                } => Some((a, status, model_view)),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 3);
        let span = &results[0].0;
        assert!(results.iter().all(|r| &r.0 == span));
        assert_eq!(results[0].1, ToolStatus::Ok);
        assert_eq!(results[1].1, ToolStatus::Error);
        assert!(results[1].2.contains("parent error"));
        assert_eq!(results[2].1, ToolStatus::Ok);
        assert_eq!(
            history.artifact_slice(&span.id, 65_534, 4).unwrap(),
            [42; 4]
        );
        SqliteJournal::open_existing(path).unwrap();
    }
}

#[tokio::test]
async fn custom_raw_output_obeys_the_memory_capture_limit() {
    let cap = 2 * 1024 * 1024;
    let tool = fn_tool(spec("capture"), move |_: Value, _| async move {
        Ok(ToolOutput {
            raw: Some(vec![1; cap + 1]),
            ..ToolOutput::default()
        })
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("a", "capture", json!({}))]), say("done")]),
        model(),
    )
    .tools(vec![Arc::new(tool)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    s.prompt("capture").await.unwrap();
    let recs = s.page(Seq(0), 32).await.unwrap();
    assert!(recs.iter().any(|r| matches!(&r.entry,
        Entry::ToolResult { artifact: Some(span), .. } if span.bytes == cap as u64 && !span.complete)));
    s.close().await.unwrap();
}

#[tokio::test]
async fn parent_joins_workspace_loading_after_child_waiter_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(tokio::sync::Notify::new());
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked = std::sync::Mutex::new(blocked);
    let probe = fn_tool(spec("child"), {
        let (entered, dropped) = (entered.clone(), dropped.clone());
        move |_: Value, ctx: ToolContext| {
            let (entered, dropped) = (entered.clone(), dropped.clone());
            async move {
                let mut child = ChildSession::new("child");
                child.cwd = Some("sub".into());
                tokio::select! {
                    _ = entered.notified() => {},
                    result = ctx.spawn_child(child) => panic!("unexpected child completion: {result:?}"),
                }
                dropped.notify_one();
                Ok(ToolOutput::default())
            }
        }
    });
    let provider = Arc::new(ScriptedProvider::new([
        calls(vec![call("child", "child", json!({}))]),
        say("done"),
    ]));
    let profile = Runtime::builder(provider.clone(), model())
        .cwd(dir.path())
        .tools(vec![Arc::new(probe)])
        .build_profile()
        .unwrap()
        .with_workspace_prompt(move |cwd| {
            if cwd.ends_with("sub") {
                entered.notify_one();
                blocked
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            Ok(|_: ion_agent::ToolSurface<'_>| String::new())
        })
        .unwrap();
    let s = Runtime::new(profile).open_memory().await.unwrap();
    let mut run = Box::pin(s.prompt("child"));
    tokio::select! {
        _ = dropped.notified() => {},
        result = &mut run => panic!("tool did not drop its waiter: {result:?}"),
    }
    let early = timeout(Duration::from_millis(100), &mut run).await;
    release.send(()).unwrap();
    assert!(
        early.is_err(),
        "parent settled while workspace loader was blocked"
    );
    run.await.unwrap();
    assert_eq!(provider.requests().len(), 2);
    s.close().await.unwrap();
}

#[tokio::test]
async fn rejected_child_workspace_never_loads_resources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("parent");
    std::fs::create_dir(&root).unwrap();
    let policy = Policy {
        permissions: HostPermissions::Seatbelt,
        ..Default::default()
    };
    let probe = fn_tool(spec("child"), |_: Value, ctx: ToolContext| async move {
        let mut child = ChildSession::new("child");
        child.cwd = Some("..".into());
        assert!(matches!(
            ctx.spawn_child(child).await,
            Err(RuntimeError::InvalidConfig(_))
        ));
        Ok(ToolOutput {
            model_view: "rejected".into(),
            ..Default::default()
        })
    })
    .with_execution_policy(policy.clone());
    let loaded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = loaded.clone();
    let profile = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("child", "child", json!({}))]), say("done")]),
        model(),
    )
    .cwd(&root)
    .policy(policy)
    .tools(vec![Arc::new(probe)])
    .build_profile()
    .unwrap()
    .with_workspace_prompt(move |cwd| {
        log.lock().unwrap().push(cwd.to_owned());
        Ok(|_: ion_agent::ToolSurface<'_>| String::new())
    })
    .unwrap();
    let s = Runtime::new(profile).open_memory().await.unwrap();
    s.prompt("child").await.unwrap();
    assert!(s.page(Seq(0), 32).await.unwrap().iter().any(
        |r| matches!(&r.entry, Entry::ToolResult { model_view, .. } if model_view == "rejected")
    ));
    s.close().await.unwrap();
    assert_eq!(*loaded.lock().unwrap(), [root.canonicalize().unwrap()]);
}

#[tokio::test(flavor = "current_thread")]
async fn child_keeps_its_workspace_through_a_long_tool_loop() {
    const ROUNDS: usize = 256;
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let (tx, workspaces) = std::sync::mpsc::channel();
    let child_tool = fn_tool(spec("leaf"), move |_: Value, ctx: ToolContext| {
        tx.send(ctx.cwd).unwrap();
        async { Ok(ToolOutput::default()) }
    });
    let probe = fn_tool(spec("child"), |_: Value, ctx: ToolContext| async move {
        let rounds = (0..ROUNDS).map(|i| calls(vec![call(&format!("leaf{i}"), "leaf", json!({}))]));
        let provider = ScriptedProvider::new(rounds.chain([say("finished")]));
        let mut child = ChildSession::new("child");
        child.cwd = Some("sub/../sub".into());
        child.tools = Some(vec!["leaf".into()]);
        child.model = Some(ion_agent::ResolvedModel::new(Arc::new(provider), model()));
        let out = ctx.spawn_child(child).await.unwrap();
        let summary = out.summary().unwrap();
        assert_eq!(summary.outcome, TurnOutcome::Completed);
        assert_eq!(summary.text, "finished");

        let mut child = ChildSession::new("child");
        child.cwd = Some("missing".into());
        assert!(matches!(
            ctx.spawn_child(child).await,
            Err(RuntimeError::Io(_))
        ));
        Ok(ToolOutput {
            model_view: "checked".into(),
            ..ToolOutput::default()
        })
    });
    let rt = Runtime::builder(
        ScriptedProvider::new([calls(vec![call("child", "child", json!({}))]), say("done")]),
        model(),
    )
    .cwd(dir.path())
    .tools(vec![Arc::new(probe), Arc::new(child_tool)])
    .build()
    .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert_eq!(s.prompt("child").await.unwrap().text, "done");
    assert!(s.page(Seq(0), 32).await.unwrap().iter().any(
        |r| matches!(&r.entry, Entry::ToolResult { model_view, .. } if model_view == "checked")
    ));
    let cwd = sub.canonicalize().unwrap();
    assert!(workspaces.try_iter().eq(std::iter::repeat_n(cwd, ROUNDS)));
    s.close().await.unwrap();
}

#[tokio::test]
async fn keyed_retry_reports_active_then_settled_receipt_status() {
    let (tx, rx) = oneshot::channel();
    let provider = ScriptedProvider::from_streams([Ok(Box::pin(stream::once(async {
        rx.await.unwrap();
        Ok(StreamEvent::Done(say("resumed")))
    })) as EventStream)]);
    let rt = Runtime::builder(provider, model()).build().unwrap();
    let s = rt.open_memory().await.unwrap();
    let key = RequestKey("k-status".into());
    let a = s.submit_keyed(key.clone(), input("begin")).await.unwrap();
    assert!(matches!(a, Admission::Started(_)));

    let b = s.submit_keyed(key.clone(), input("begin")).await.unwrap();
    assert!(matches!(&b, Admission::Existing { status, .. } if *status == ReceiptStatus::Active));
    assert_eq!(b.turn(), a.turn());

    tx.send(()).unwrap();
    assert_eq!(s.wait(a.turn()).await.unwrap().text, "resumed");
    let c = s.submit_keyed(key.clone(), input("begin")).await.unwrap();
    assert!(matches!(
        &c,
        Admission::Existing { status, .. }
            if *status == ReceiptStatus::Settled(TurnOutcome::Completed)
    ));
    assert!(matches!(
        s.submit_keyed(key, input("changed")).await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(_)))
    ));
    s.close().await.unwrap();
}

#[tokio::test]
async fn passive_keyed_retry_resolves_receipt_without_a_provider() {
    struct Down;
    impl ModelProvider for Down {
        fn stream(&self, _: Arc<Request>) -> StreamFuture<'_> {
            Box::pin(std::future::pending())
        }
        fn available(&self) -> bool {
            false
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let rt = Runtime::builder(Down, model()).build().unwrap();
    let mut db = SqliteJournal::open_new(&path, SessionId("lost".into())).unwrap();
    let key = RequestKey("k-passive".into());
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: Some(key.clone()),
            input: input("begin"),
            authority: rt.profile().authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    let turn = db.head().unwrap().active.unwrap().turn;
    drop(db);

    let s = rt.open_existing(&path).await.unwrap();
    assert!(s.status_detail().await.unwrap().passive());
    // The provider is unavailable, yet the committed key resolves its
    // receipt instead of failing authentication.
    let retry = s.submit_keyed(key.clone(), input("begin")).await.unwrap();
    assert!(matches!(
        &retry,
        Admission::Existing { receipt, status }
            if receipt.turn == turn && *status == ReceiptStatus::PassiveNeedsRecovery
    ));
    assert!(matches!(
        s.submit_keyed(key, input("changed")).await,
        Err(RuntimeError::Machine(MachineError::KeyConflict(_)))
    ));
    s.close().await.unwrap();
}
