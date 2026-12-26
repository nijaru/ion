use std::{path::PathBuf, sync::Arc};

use ion_agent::*;
use ion_session::{Event, Journal, SqliteJournal, TurnMachine};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Semaphore;

use super::{
    call, calls,
    extensions::{spec, started},
    input, model, say,
};

#[tokio::test]
async fn child_inherits_profile_and_joins_on_parent_cancellation() {
    let dir = tempdir().unwrap();
    let cwd = dir.path().join("child");
    std::fs::create_dir(&cwd).unwrap();
    let enter = Arc::new(Semaphore::new(0));
    let cancel = Arc::new(Semaphore::new(0));
    let exit = Arc::new(Semaphore::new(0));
    let child: Arc<dyn Tool> = Arc::new(fn_tool(spec("block"), {
        let (enter, cancel, exit) = (enter.clone(), cancel.clone(), exit.clone());
        let cwd = cwd.canonicalize().unwrap();
        move |_: Value, ctx: ToolContext| {
            assert_eq!(ctx.cwd, cwd);
            let (enter, cancel, exit) = (enter.clone(), cancel.clone(), exit.clone());
            async move {
                enter.add_permits(1);
                ctx.cancel.cancelled().await;
                cancel.add_permits(1);
                started(&exit).await;
                Err(ToolError::Cleanup("child worker failed to join".into()))
            }
        }
    }));
    let parent: Arc<dyn Tool> = Arc::new(fn_tool(
        spec("parent"),
        |_: Value, ctx: ToolContext| async move {
            for spec in [
                ChildSession {
                    tools: Some(vec!["missing".into()]),
                    ..ChildSession::new("child")
                },
                ChildSession {
                    memory: true,
                    resume: Some("00000000-0000-0000-0000-000000000000".into()),
                    ..ChildSession::new("child")
                },
                ChildSession {
                    cwd: Some(PathBuf::from("parent.db")),
                    ..ChildSession::new("child")
                },
            ] {
                assert!(matches!(
                    ctx.spawn_child(spec).await,
                    Err(RuntimeError::InvalidConfig(_))
                ));
            }
            let child = ctx.spawn_child(ChildSession {
                cwd: Some(PathBuf::from("child")),
                ..ChildSession::new("child")
            });
            tokio::select! {
                _ = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                out = child => out.map(|_| ToolOutput::default()).map_err(|e| ToolError::Failed(e.to_string())),
            }
        },
    ));
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![call("1", "parent", json!({}))]),
        calls(vec![call("2", "block", json!({}))]),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .cwd(dir.path())
        .tools(vec![parent, child])
        .build()
        .unwrap();
    let s = rt
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();
    let turn = s.submit(input("parent")).await.unwrap().turn();
    started(&enter).await;
    let mut stop = Box::pin(s.interrupt());
    assert!(futures_util::poll!(&mut stop).is_pending());
    started(&cancel).await;
    assert!(futures_util::poll!(&mut stop).is_pending());
    let child = std::fs::read_dir(dir.path().join(ChildSession::CHILDREN_DIR))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "db"))
        .unwrap();
    assert!(SqliteJournal::open_existing(&child).is_err());
    exit.add_permits(1);
    let report = stop.await.unwrap();
    assert_eq!(report.cleanup_errors.len(), 1);
    assert!(report.cleanup_errors[0].contains("child worker failed to join"));
    assert!(report.cleanup_errors[0].contains(child.file_stem().unwrap().to_str().unwrap()));
    assert_eq!(s.wait(turn).await.unwrap().outcome, TurnOutcome::Stopped);
    let head = SqliteJournal::open_existing(&child)
        .unwrap()
        .head()
        .unwrap();
    assert!(head.active.is_none());
    let req = script.requests();
    assert_eq!(req[0].session_id.as_ref(), Some(&s.id().0));
    assert_eq!(req[1].session_id.as_ref(), Some(&head.session.0));
    assert_ne!(req[0].session_id, req[1].session_id);
    assert_eq!(
        s.close().await.unwrap().cleanup_errors,
        report.cleanup_errors
    );
}

#[tokio::test]
async fn tool_cancellation_before_actor_admission_rejects_queued_delegation() {
    let parent = fn_tool(spec("parent"), |_: Value, ctx: ToolContext| async move {
        let mut launch = Box::pin(ctx.delegate(ChildSession::new("child"), |_, _| {
            panic!("unaccepted launch ran")
        }));
        // On this single-thread runtime the actor cannot dequeue the request
        // between polling its sender and cancelling just this tool.
        assert!(futures_util::poll!(&mut launch).is_pending());
        ctx.cancel.cancel();
        assert!(matches!(
            launch.await,
            Err(RuntimeError::Tool(ToolError::Cancelled))
        ));
        Ok(ToolOutput::default())
    });
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![call("1", "parent", json!({}))]),
        say("parent done"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .tools(vec![Arc::new(parent)])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    assert_eq!(s.prompt("delegate").await.unwrap().text, "parent done");
    assert!(
        s.page(ion_session::Seq(0), 64)
            .await
            .unwrap()
            .iter()
            .all(|r| !matches!(r.entry, ion_session::Entry::Delegated { .. }))
    );
    assert_eq!(script.requests().len(), 2);
    s.close().await.unwrap();
}

#[tokio::test]
async fn child_cleanup_reaches_parent_settlement_once_even_when_handled() {
    let parent = fn_tool(spec("parent"), |_: Value, ctx: ToolContext| async move {
        let result = ctx.spawn_child(ChildSession::new("child")).await;
        assert!(
            matches!(result, Err(RuntimeError::Tool(ToolError::Cleanup(ref msg))) if msg == "join failed"),
            "{result:?}"
        );
        Ok(ToolOutput::default())
    });
    let worker = fn_tool(spec("worker"), |_: Value, _| async {
        Err(ToolError::Cleanup("join failed".into()))
    });
    let script = ScriptedProvider::new([
        calls(vec![call("1", "parent", json!({}))]),
        calls(vec![call("2", "worker", json!({}))]),
        say("child done"),
        say("parent done"),
    ]);
    let rt = Runtime::builder(script, model())
        .tools(vec![Arc::new(parent), Arc::new(worker)])
        .build()
        .unwrap();
    let s = rt.open_memory().await.unwrap();
    let run = s.submit(input("delegate")).await.unwrap();
    assert_eq!(s.wait(run.turn()).await.unwrap().text, "parent done");
    assert!(
        matches!(run.wait().await, Err(RuntimeError::Tool(ToolError::Cleanup(msg))) if msg == "join failed")
    );
    assert_eq!(s.close().await.unwrap().cleanup_errors, ["join failed"]);
}

#[tokio::test]
async fn implicit_child_tools_do_not_promote_nested_reservations() {
    let parent: Arc<dyn Tool> = Arc::new(fn_tool(
        spec("parent"),
        |_: Value, ctx: ToolContext| async move {
            ctx.spawn_child(ChildSession::new("child"))
                .await
                .map_err(|err| ToolError::Failed(err.to_string()))?;
            Ok(ToolOutput::default())
        },
    ));
    let optional: Arc<dyn Tool> = Arc::new(fn_tool(spec("optional"), |_: Value, _| async {
        Ok(ToolOutput::default())
    }));
    let catalog = ToolCatalog::new([parent, optional])
        .unwrap()
        .with_toolbox(None)
        .unwrap();
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![call("1", "parent", json!({}))]),
        say("child done"),
        say("parent done"),
    ]));
    let rt = Runtime::builder(script.clone(), model())
        .catalog(catalog)
        .reserve_tool(spec("optional"))
        .build()
        .unwrap();
    let session = rt.open_memory().await.unwrap();
    session.prompt("delegate").await.unwrap();
    session.close().await.unwrap();
    let requests = script.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].tools.iter().any(|spec| spec.name == "toolbox"));
    assert!(!requests[1].tools.iter().any(|spec| spec.name == "optional"));
    assert!(requests[1].tools.iter().any(|spec| spec.name == "toolbox"));
}

#[tokio::test]
async fn settled_child_reuses_tool_names_with_current_implementations() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("parent.db");
    let run = |identity: &'static str, resume: Option<String>| {
        let path = &path;
        async move {
            let parent = fn_tool(spec("parent"), move |_: Value, ctx: ToolContext| {
                let resume = resume.clone();
                async move {
                    let child = ctx
                        .spawn_child(ChildSession {
                            resume,
                            ..ChildSession::new("work")
                        })
                        .await
                        .map_err(|e| ToolError::Failed(e.to_string()))?;
                    Ok(ToolOutput {
                        model_view: child.child_id,
                        ..Default::default()
                    })
                }
            })
            .with_execution_identity(identity);
            let provider = Arc::new(ScriptedProvider::new([
                calls(vec![call("delegate", "parent", json!({}))]),
                say("child done"),
                say("parent done"),
            ]));
            let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(parent)];
            tools.push(super::extensions::unit(identity));
            let session = Runtime::builder(provider.clone(), model())
                .tools(tools)
                .build()
                .unwrap()
                .open_or_create(path)
                .await
                .unwrap();
            assert_eq!(
                session.prompt("delegate").await.unwrap().text,
                "parent done"
            );
            session.close().await.unwrap();
            let requests = provider.requests();
            assert_eq!(requests.len(), 3);
            let names: Vec<_> = requests[1].tools.iter().map(|t| t.name.as_str()).collect();
            if identity == "first" {
                assert_eq!(names, ["first", "parent"]);
            } else {
                assert_eq!(names, ["parent"]);
            }
            let last = requests.last().unwrap().messages.last().unwrap();
            let [ContentPart::ToolResult { text, is_error, .. }] = last.parts.as_slice() else {
                panic!("expected the latest delegation result: {last:?}");
            };
            assert!(!is_error, "{text}");
            text.clone()
        }
    };
    let id = run("first", None).await;
    assert_eq!(run("second", Some(id.clone())).await, id);
}

#[tokio::test]
async fn reopening_a_passive_child_settles_unsafe_intent_before_follow_up() {
    resume_child(StopReason::EndTurn).await;
}

#[tokio::test]
async fn truncated_child_recovery_does_not_admit_the_follow_up() {
    resume_child(StopReason::MaxTokens).await;
}

async fn resume_child(stop: StopReason) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempdir().unwrap();
    let id = "00000000-0000-0000-0000-000000000123";
    let count = Arc::new(AtomicUsize::new(0));
    let leaf = Arc::new(fn_tool(spec("unsafe"), {
        let count = count.clone();
        move |_: Value, _| {
            count.fetch_add(1, Ordering::Relaxed);
            async { Ok(ToolOutput::default()) }
        }
    }));
    let parent = Arc::new(fn_tool(
        spec("parent"),
        move |_: Value, ctx: ToolContext| async move {
            let out = ctx
                .spawn_child(ChildSession {
                    resume: Some(id.into()),
                    tools: Some(vec!["unsafe".into()]),
                    ..ChildSession::new("follow up")
                })
                .await
                .map_err(|err| {
                    let RuntimeError::SavedChild(failure) = err else {
                        panic!("{err}")
                    };
                    assert_eq!(failure.child_id, id);
                    assert_eq!(failure.journal.file_stem().unwrap(), id);
                    assert!(!failure.uncertain());
                    ToolError::Failed(failure.to_string())
                })?;
            Ok(ToolOutput {
                model_view: out.summary().unwrap().text.clone(),
                ..ToolOutput::default()
            })
        },
    ));
    let complete = stop == StopReason::EndTurn;
    let mut responses = vec![
        calls(vec![call("parent", "parent", json!({}))]),
        Response {
            stop,
            ..say("recovered child")
        },
    ];
    if complete {
        responses.push(say("follow-up done"));
    }
    responses.push(say("parent done"));
    let script = Arc::new(ScriptedProvider::new(responses));
    let rt = Runtime::builder(script.clone(), model())
        .cwd(dir.path())
        .tools(vec![parent, leaf.clone()])
        .build()
        .unwrap();
    let s = rt
        .open_or_create(dir.path().join("parent.db"))
        .await
        .unwrap();

    let children = dir.path().join(ChildSession::CHILDREN_DIR);
    std::fs::create_dir_all(&children).unwrap();
    let path = children.join(format!("{id}.db"));
    let mut db = SqliteJournal::open_new_delegated(
        &path,
        SessionId(id.into()),
        None,
        ion_session::DelegationOrigin {
            parent: s.id().clone(),
            occurrence: ion_session::OccurrenceId {
                seq: ion_session::Seq(1),
                idx: 0,
            },
        },
    )
    .unwrap();
    let mut profile = (**rt.profile()).clone();
    profile.tools = ToolCatalog::new([leaf.clone() as Arc<dyn Tool>]).unwrap();
    let start = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::Submit {
            key: None,
            input: input("interrupted child"),
            authority: profile.authority(),
            wall_ms: WallMs(1),
        },
    )
    .unwrap();
    db.commit(start.into_plan().unwrap()).unwrap();
    let a = db.head().unwrap().active.unwrap();
    let step = TurnMachine::step(
        &db.head().unwrap(),
        None,
        Event::ModelDone {
            turn: a.turn,
            attempt: a.in_flight_attempt.unwrap(),
            rejected: Vec::new(),
            wall_ms: WallMs(2),
            resp: calls(vec![call("lost", "unsafe", json!({}))]),
        },
    )
    .unwrap();
    db.commit(step.into_plan().unwrap()).unwrap();
    assert_eq!(db.head().unwrap().active.unwrap().pending_intents.len(), 1);
    leaf.execute(
        json!({}),
        ToolContext::new(dir.path().into(), Default::default(), 0),
    )
    .await
    .unwrap();
    drop(db);

    let end = s.prompt("resume child").await.unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    let req = script.requests();
    assert_eq!(req.len(), if complete { 4 } else { 3 });
    assert_eq!(end.text, "parent done");
    assert!(
        req[1]
            .messages
            .iter()
            .flat_map(|msg| &msg.parts)
            .any(|part| matches!(
                part, ContentPart::ToolResult { call_id, is_error: true, .. } if call_id == "lost"
            ))
    );
    if complete {
        assert_eq!(req[2].messages.last(), Some(&input("follow up")));
    }
    assert!(req.last().unwrap().messages.iter().flat_map(|msg| &msg.parts).any(|part| matches!(
        part, ContentPart::ToolResult { text, is_error, .. } if
            if complete { !is_error && text == "follow-up done" }
            else { *is_error && text.contains("token limit") && text.contains("follow-up not submitted") }
    )));
    let h = SqliteHistory::open(&path).unwrap();
    assert!(h.unfinished_turn().unwrap().is_none());
    let records = h.page(Seq(0), 64).unwrap();
    assert_eq!(
        records
            .iter()
            .filter(|rec| matches!(rec.entry, Entry::TurnStarted { .. }))
            .count(),
        if complete { 2 } else { 1 }
    );
    assert!(records.iter().any(|rec| matches!(
        &rec.entry, Entry::ToolResult { call_id, status: ToolStatus::Unknown, .. } if call_id == "lost"
    )));
    s.close().await.unwrap();
}

#[tokio::test]
async fn resume_rejects_mismatched_child_session_or_parent_origin() {
    for wrong_session in [true, false] {
        let dir = tempdir().unwrap();
        let id = "00000000-0000-0000-0000-000000000456";
        let parent_tool = Arc::new(fn_tool(
            spec("parent"),
            move |_: Value, ctx: ToolContext| async move {
                let err = ctx
                    .spawn_child(ChildSession {
                        resume: Some(id.into()),
                        ..ChildSession::new("follow up")
                    })
                    .await
                    .unwrap_err();
                Ok(ToolOutput {
                    model_view: err.to_string(),
                    ..ToolOutput::default()
                })
            },
        ));
        let script = Arc::new(ScriptedProvider::new([
            calls(vec![call("p", "parent", json!({}))]),
            say("done"),
        ]));
        let rt = Runtime::builder(script.clone(), model())
            .cwd(dir.path())
            .tools(vec![parent_tool])
            .build()
            .unwrap();
        let s = rt
            .open_or_create(dir.path().join("parent.db"))
            .await
            .unwrap();
        let children = dir.path().join(ChildSession::CHILDREN_DIR);
        std::fs::create_dir_all(&children).unwrap();
        let path = children.join(format!("{id}.db"));
        let session = if wrong_session {
            SessionId("different-child".into())
        } else {
            SessionId(id.into())
        };
        let parent = if wrong_session {
            s.id().clone()
        } else {
            SessionId("different-parent".into())
        };
        drop(
            SqliteJournal::open_new_delegated(
                &path,
                session,
                None,
                ion_session::DelegationOrigin {
                    parent,
                    occurrence: ion_session::OccurrenceId {
                        seq: ion_session::Seq(1),
                        idx: 0,
                    },
                },
            )
            .unwrap(),
        );

        s.prompt("try").await.unwrap();
        let last = script
            .requests()
            .last()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .clone();
        let [ContentPart::ToolResult { text, .. }] = last.parts.as_slice() else {
            panic!("expected tool result: {last:?}");
        };
        if wrong_session {
            assert!(text.contains("session ID does not match"), "{text}");
        } else {
            assert!(text.contains("does not belong to this parent"), "{text}");
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn child_progress_surfaces_in_parent_live_output() {
    use tokio::sync::Notify;

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let leaf = Arc::new(fn_tool(spec("inspect_leaf"), {
        let entered = entered.clone();
        let release = release.clone();
        move |_: Value, _| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.notify_one();
                release.notified().await;
                Ok(ToolOutput {
                    model_view: "leaf ok".into(),
                    ..ToolOutput::default()
                })
            }
        }
    }));
    let parent_tool = Arc::new(fn_tool(
        spec("delegate"),
        move |_: Value, ctx: ToolContext| async move {
            let out = ctx
                .spawn_child(ChildSession {
                    tools: Some(vec!["inspect_leaf".into()]),
                    ..ChildSession::new("run leaf")
                })
                .await
                .unwrap();
            Ok(ToolOutput {
                model_view: out.summary().unwrap().text.clone(),
                ..ToolOutput::default()
            })
        },
    ));
    let script = Arc::new(ScriptedProvider::new([
        calls(vec![call("p", "delegate", json!({}))]),
        calls(vec![call("c", "inspect_leaf", json!({}))]),
        say("child done"),
        say("parent done"),
    ]));
    let s = Runtime::builder(script, model())
        .tools(vec![parent_tool, leaf])
        .build()
        .unwrap()
        .open_memory()
        .await
        .unwrap();
    let mut observer = s.observe();
    let prompt = tokio::spawn({
        let s = s.client();
        async move { s.prompt("go").await.unwrap() }
    });
    entered.notified().await;
    let saw_child_tool = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(notice) = observer.recv().await {
            if let ion_agent::Notice::Live { tail, .. } = notice
                && tail
                    .active_tools
                    .iter()
                    .any(|t| t.output.contains("inspect_leaf"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(saw_child_tool);
    release.notify_one();
    assert_eq!(prompt.await.unwrap().text, "parent done");
    s.close().await.unwrap();
}
